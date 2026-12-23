use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{any, get};
use hyper_util::rt::TokioIo;
use nostr_push_server::PushServer;
use nostr_push_server::http::client_addr;
use scheduler_dvm::Dvm;
use sha2::{Digest, Sha256};
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tower::ServiceExt;

use crate::admin;
use crate::blocks::Blocks;
use crate::config::Config;
use crate::files::FileServer;
use crate::metrics::{self, Metrics};
use crate::relay::InboxRelay;
use crate::turn::TurnServer;

pub struct AppState {
    pub config: Config,
    pub relay: Option<Arc<InboxRelay>>,
    pub push: Option<PushServer>,
    pub scheduler: Option<Arc<Dvm>>,
    pub files: Option<Arc<FileServer>>,
    pub turn: Option<Arc<TurnServer>>,
    pub blocks: Arc<Blocks>,
    pub metrics: Arc<Metrics>,
}

pub fn router(state: AppState) -> anyhow::Result<Router> {
    let state = Arc::new(state);
    let mut router = Router::new()
        .route("/", get(root).options(preflight))
        .route("/icon.png", get(icon))
        .route("/healthz", get(health))
        .route("/metrics", get(all_metrics))
        .with_state(state.clone());
    if let Some(push) = &state.push {
        router = router.nest("/push", push.router());
    }
    if let Some(scheduler) = &state.scheduler {
        let scheduler = scheduler.router();
        let with_last_slash = scheduler.clone();
        // Some clients add it to the address of a relay, and `nest` does not take it.
        let with_last_slash = any(move |mut request: Request| {
            *request.uri_mut() = Uri::from_static("/");
            with_last_slash.oneshot(request)
        });
        router = router
            .nest("/scheduler", scheduler)
            .route("/scheduler/", with_last_slash);
    }
    if let Some(files) = &state.files {
        router = router.merge(files.router());
    }
    if let Some(turn) = &state.turn {
        router = router.merge(turn.router());
    }
    let shut_out = axum::middleware::from_fn_with_state(state.clone(), shut_out);
    router = router.layer(shut_out);
    // After it: nobody can shut themselves out of the admin.
    Ok(match state.config.admins.is_empty() {
        true => router,
        false => router.nest("/admin", admin::router(state)?),
    })
}

async fn shut_out(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    let trusted = state.config.trust_proxy_headers;
    let client = client_addr(request.headers(), peer.ip(), trusted);
    if state.blocks.has_address(client) {
        return (StatusCode::FORBIDDEN, "not welcome here").into_response();
    }
    next.run(request).await
}

/// NIP-11 wants them.
const CORS: [(header::HeaderName, &str); 3] = [
    (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
    (header::ACCESS_CONTROL_ALLOW_HEADERS, "*"),
    (header::ACCESS_CONTROL_ALLOW_METHODS, "GET, OPTIONS"),
];

async fn preflight() -> Response {
    (StatusCode::NO_CONTENT, CORS).into_response()
}

/// The relay for a websocket, its NIP-11 document for who asks, or a page.
async fn root(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    let Some(relay) = &state.relay else {
        return Html(page(&state.config)).into_response();
    };
    if is_upgrade(request.headers()) {
        let trusted = state.config.trust_proxy_headers;
        let client = client_addr(request.headers(), peer.ip(), trusted);
        return upgrade(relay.clone(), request, SocketAddr::new(client, peer.port()));
    }
    let accepts = request
        .headers()
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok());
    if accepts.is_some_and(|accepts| accepts.contains("application/nostr+json")) {
        let json = [(header::CONTENT_TYPE, "application/nostr+json")];
        return (CORS, json, relay.information().to_string()).into_response();
    }
    Html(page(&state.config)).into_response()
}

async fn icon() -> Response {
    let headers = [
        (header::CONTENT_TYPE, "image/png"),
        (header::CACHE_CONTROL, "public, max-age=86400"),
        (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
    ];
    (headers, include_bytes!("relay/icon.png")).into_response()
}

fn is_upgrade(headers: &HeaderMap) -> bool {
    let has = |name, value: &str| {
        let found = headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        found
            .split(',')
            .any(|part| part.trim().eq_ignore_ascii_case(value))
    };
    has(header::UPGRADE, "websocket") && has(header::CONNECTION, "upgrade")
}

fn upgrade(relay: Arc<InboxRelay>, mut request: Request, client: SocketAddr) -> Response {
    let Some(key) = request.headers().get(header::SEC_WEBSOCKET_KEY) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let accept = derive_accept_key(key.as_bytes());
    let upgraded = hyper::upgrade::on(&mut request);
    tokio::spawn(async move {
        // Nothing to say about a connection that ends badly: its address must not be in the log.
        if let Ok(upgraded) = upgraded.await {
            let _ = relay
                .local
                .take_connection(TokioIo::new(upgraded), client)
                .await;
        }
    });
    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(header::UPGRADE, "websocket")
        .header(header::CONNECTION, "Upgrade")
        .header(header::SEC_WEBSOCKET_ACCEPT, accept)
        .body(Body::empty())
        .expect("the headers are valid")
}

fn page(config: &Config) -> String {
    let mut services = String::new();
    if config.relay.enabled
        && let Ok(url) = config.relay_url()
    {
        services += &format!(
            "<li>Inbox relay for private messages: <code>{}</code></li>",
            escape(url.as_str())
        );
    }
    if config.push.enabled {
        services += &format!(
            "<li>Push server: <code>{}</code></li>",
            escape(&config.push_url())
        );
    }
    if config.scheduler.enabled
        && let Ok(url) = config.scheduler_url()
    {
        services += &format!(
            "<li>Scheduler, to send a message later: <code>{}</code></li>",
            escape(url.as_str())
        );
    }
    if config.files.enabled {
        services += &format!(
            "<li>File server for encrypted files, kept {} days: <code>{}</code></li>",
            config.files.retention_days,
            escape(&config.http_url())
        );
    }
    if config.turn.enabled {
        services += &format!(
            "<li>Relay of calls (TURN), for those who have an inbox here: <code>{}</code></li>",
            escape(&config.turn_url())
        );
    }
    format!(
        "<!doctype html><html lang=en><meta charset=utf-8>\
         <meta name=viewport content=\"width=device-width\"><title>iolite-server</title>\
         <h1>iolite-server</h1><p>A server for private messages on Nostr.</p><ul>{services}</ul>\
         <p><a href=\"{}\">Source code</a></p></html>",
        env!("CARGO_PKG_REPOSITORY"),
    )
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

impl AppState {
    /// What does not work, in words.
    pub async fn failing(&self) -> Vec<&'static str> {
        let mut failing = Vec::new();
        if let Some(relay) = &self.relay
            && !relay.is_healthy().await
        {
            failing.push("the relay cannot read its events");
        }
        if let Some(scheduler) = &self.scheduler
            && !scheduler.is_healthy().await
        {
            failing.push("the scheduler does not work");
        }
        if let Some(files) = &self.files
            && !files.is_healthy().await
        {
            failing.push("the file server cannot read its list of files");
        }
        failing
    }
}

async fn health(State(state): State<Arc<AppState>>) -> Response {
    let failing = state.failing().await;
    match failing.is_empty() {
        true => "ok".into_response(),
        false => (StatusCode::SERVICE_UNAVAILABLE, failing.join("\n")).into_response(),
    }
}

async fn all_metrics(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let Some(token) = &state.config.metrics_token else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let given = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let given = given
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or_default();
    // Compared through hashes, so the response time says nothing about the token.
    if Sha256::digest(given) != Sha256::digest(token) {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
        )
            .into_response();
    }
    let mut text = String::new();
    if let Some(relay) = &state.relay {
        text += &state
            .metrics
            .render_relay(&relay.stored(), &relay.stored_data());
    }
    if let Some(push) = &state.push {
        text += &push.metrics();
    }
    if let Some(scheduler) = &state.scheduler {
        match scheduler.metrics().await {
            Ok(metrics) => text += &metrics,
            Err(e) => tracing::error!("cannot read the metrics of the scheduler: {e:#}"),
        }
    }
    if let Some(files) = &state.files {
        text += &state.metrics.render_files(&files.stored());
    }
    if let Some(turn) = &state.turn {
        text += &metrics::render_turn(turn.relays(), turn.carried());
    }
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], text).into_response()
}
