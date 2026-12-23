//! The page of the operator: what the server holds, what fails, and who is shut out.
//! Never who writes to whom, nor what.

mod session;

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use nostr::prelude::*;
use scheduler_dvm::admin::nip98;
use scheduler_dvm::store::{JobQuery, JobRow, JobState};
use serde::Deserialize;
use serde_json::{Value, json};

use self::session::Sessions;
use crate::blocks::{Block, Target};
use crate::http::AppState;
use crate::metrics::Stored;

/// How many jobs of the scheduler a page shows.
const JOBS_PER_PAGE: u32 = 50;

const MAX_REASON: usize = 200;

/// A page of another site cannot send it.
const FROM_THE_PAGE: &str = "x-requested-with";

struct Admin {
    server: Arc<AppState>,
    admins: Vec<PublicKey>,
    sessions: Sessions,
    used: nip98::ReplayGuard,
}

type Shared = State<Arc<Admin>>;

pub fn router(server: Arc<AppState>) -> anyhow::Result<Router> {
    let admin = Admin {
        admins: server.config.admin_keys()?,
        sessions: Sessions::default(),
        used: nip98::ReplayGuard::default(),
        server,
    };
    Ok(Router::new()
        .route("/", get(page))
        .route("/admin.css", get(style))
        .route("/admin.js", get(script))
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/overview", get(overview))
        .route("/api/jobs", get(jobs))
        .route("/api/jobs/{id}/cancel", post(cancel))
        .route("/api/jobs/{id}/retry", post(retry))
        .route("/api/blocks", post(block))
        .route("/api/blocks/remove", post(unblock))
        .with_state(Arc::new(admin)))
}

fn asset(kind: &'static str, content: &'static str) -> Response {
    let headers: [(HeaderName, &str); 6] = [
        (header::CONTENT_TYPE, kind),
        (header::CACHE_CONTROL, "no-cache"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::REFERRER_POLICY, "no-referrer"),
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
             img-src data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        ),
    ];
    (headers, content).into_response()
}

async fn page() -> Response {
    asset("text/html; charset=utf-8", include_str!("page.html"))
}

async fn style() -> Response {
    asset("text/css; charset=utf-8", include_str!("admin.css"))
}

async fn script() -> Response {
    asset("text/javascript; charset=utf-8", include_str!("admin.js"))
}

struct ApiError(StatusCode, String);

fn wrong(message: impl Into<String>) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, message.into())
}

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        tracing::error!("the admin failed: {error:#}");
        let message = "internal error, the log of the server has more";
        Self(StatusCode::INTERNAL_SERVER_ERROR, message.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let error = Json(json!({ "error": self.1 }));
        (self.0, [(header::CACHE_CONTROL, "no-store")], error).into_response()
    }
}

/// Someone who logged in. What changes something also has to come from the page.
struct LoggedIn(PublicKey);

impl FromRequestParts<Arc<Admin>> for LoggedIn {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, admin: &Arc<Admin>) -> Result<Self, ApiError> {
        if parts.method != Method::GET && !parts.headers.contains_key(FROM_THE_PAGE) {
            let message = "missing X-Requested-With header";
            return Err(ApiError(StatusCode::FORBIDDEN, message.into()));
        }
        match admin.sessions.find(&parts.headers) {
            Some(pubkey) => Ok(Self(pubkey)),
            None => Err(ApiError(
                StatusCode::UNAUTHORIZED,
                "you are logged out".into(),
            )),
        }
    }
}

/// One NIP-98 signature opens a session, so the signer is not asked at each click.
async fn login(State(admin): Shared, headers: HeaderMap) -> Result<Response, ApiError> {
    let config = &admin.server.config;
    let authorization = headers.get(header::AUTHORIZATION);
    let request = nip98::Request {
        authorization: authorization.and_then(|v| v.to_str().ok()),
        method: "POST",
        urls: &[format!("{}/api/login", config.admin_url())],
        body: b"",
        require_payload: false,
    };
    let pubkey = nip98::verify(&request, Timestamp::now().as_secs(), &admin.used)
        .map_err(|message| ApiError(StatusCode::UNAUTHORIZED, message))?;
    if !admin.admins.contains(&pubkey) {
        let message = "this key is not in the admins of the configuration";
        return Err(ApiError(StatusCode::FORBIDDEN, message.into()));
    }
    let cookie = admin.sessions.open(pubkey, config.https)?;
    Ok((StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]).into_response())
}

async fn logout(State(admin): Shared, _: LoggedIn, headers: HeaderMap) -> Response {
    admin.sessions.close(&headers);
    let cookie = [(header::SET_COOKIE, session::NO_COOKIE)];
    (StatusCode::NO_CONTENT, cookie).into_response()
}

fn stored(stored: &Stored) -> Value {
    json!({ "count": stored.count, "bytes": stored.bytes, "max_bytes": stored.max_bytes })
}

fn job(row: &JobRow) -> Value {
    let relays: Vec<_> = row.relays.iter().map(RelayUrl::as_str).collect();
    json!({
        "id": row.request_id.to_hex(),
        "state": row.state.as_str(),
        "due": row.schedule_at.as_secs(),
        "relays": relays,
        "error": row.last_error,
    })
}

/// A service that is turned off is null.
async fn overview(
    State(admin): Shared,
    LoggedIn(pubkey): LoggedIn,
) -> Result<Json<Value>, ApiError> {
    let server = &admin.server;
    let config = &server.config;
    let relay = match &server.relay {
        Some(relay) => {
            let failing = relay.failing_push_servers();
            let failing = failing
                .iter()
                .map(|f| json!({ "host": f.host, "failures": f.failures }));
            Some(json!({
                "url": config.relay_url()?.as_str(),
                "inboxes": relay.inboxes().await?,
                "push_subscriptions": relay.push_subscriptions().await?,
                "messages": stored(&relay.stored()),
                "data": stored(&relay.stored_data()),
                "retention_days": config.relay.retention_days,
                "failing": failing.collect::<Vec<_>>(),
            }))
        }
        None => None,
    };
    let push = server.push.as_ref().map(|push| {
        let failing = push.failing();
        let failing = failing
            .iter()
            .map(|f| json!({ "host": f.host, "failures": f.failures, "status": f.status }));
        json!({
            "url": config.push_url(),
            "pending": push.pending(),
            "failing": failing.collect::<Vec<_>>(),
        })
    });
    let scheduler = match &server.scheduler {
        Some(scheduler) => {
            let counts = scheduler.store.state_counts().await?;
            let counts = counts
                .iter()
                .map(|(state, count)| (state.as_str().to_string(), json!(count)));
            let yesterday = Timestamp::now() - Duration::from_secs(24 * 3600);
            let failures = scheduler.store.recent_failures(JOBS_PER_PAGE).await?;
            let failed_today = failures.iter().filter(|row| row.state_at > yesterday);
            let failed_today = failed_today.count();
            Some(json!({
                "address": scheduler.address(),
                "jobs": Value::Object(counts.collect()),
                "next_due": scheduler.store.next_due().await?.map(|at| at.as_secs()),
                "failed_today": failed_today,
            }))
        }
        None => None,
    };
    let files = server.files.as_ref().map(|files| {
        json!({
            "url": config.http_url(),
            "files": stored(&files.stored()),
            "retention_days": config.files.retention_days,
        })
    });
    let turn = server.turn.as_ref().map(|turn| {
        let (relays, max_relays) = turn.relays();
        json!({
            "url": turn.addresses()[0],
            "relays": relays,
            "max_relays": max_relays,
            "bytes": turn.carried(),
        })
    });
    let mut blocks = server.blocks.list();
    blocks.reverse();
    Ok(Json(json!({
        "domain": config.domain,
        "npub": pubkey.to_bech32().unwrap_or_default(),
        "version": env!("CARGO_PKG_VERSION"),
        "problems": server.failing().await,
        "relay": relay,
        "push": push,
        "scheduler": scheduler,
        "files": files,
        "turn": turn,
        "blocks": blocks,
    })))
}

#[derive(Deserialize)]
struct JobsQuery {
    state: String,
    /// `due:id` of the last one of the page before.
    after: Option<String>,
}

impl Admin {
    fn scheduler(&self) -> Result<&scheduler_dvm::Dvm, ApiError> {
        let off = || ApiError(StatusCode::NOT_FOUND, "the scheduler is turned off".into());
        self.server.scheduler.as_deref().ok_or_else(off)
    }
}

fn id_of(text: &str) -> Result<EventId, ApiError> {
    EventId::from_hex(text).map_err(|_| wrong("invalid id"))
}

async fn jobs(
    State(admin): Shared,
    _: LoggedIn,
    Query(query): Query<JobsQuery>,
) -> Result<Json<Value>, ApiError> {
    let state: JobState = query.state.parse().map_err(|_| wrong("unknown state"))?;
    let after = match &query.after {
        Some(text) => {
            let parts = text.split_once(':');
            let parts = parts.and_then(|(due, id)| Some((due.parse::<u64>().ok()?, id)));
            let (due, id) = parts.ok_or_else(|| wrong("invalid page"))?;
            Some((Timestamp::from_secs(due), id_of(id)?))
        }
        None => None,
    };
    let wanted = JobQuery {
        state: Some(state),
        after,
        ascending: state == JobState::Scheduled,
        limit: JOBS_PER_PAGE,
        ..JobQuery::default()
    };
    let rows = admin.scheduler()?.store.list_jobs(&wanted).await?;
    let has_more = rows.len() == JOBS_PER_PAGE as usize;
    let last = rows.last().filter(|_| has_more);
    let next = last.map(|row| format!("{}:{}", row.schedule_at.as_secs(), row.request_id));
    let jobs: Vec<_> = rows.iter().map(job).collect();
    Ok(Json(json!({ "jobs": jobs, "next": next })))
}

async fn cancel(
    State(admin): Shared,
    LoggedIn(pubkey): LoggedIn,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let scheduler = admin.scheduler()?.context();
    match scheduler.operator_cancel(&id_of(&id)?, &pubkey).await? {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err(ApiError(
            StatusCode::CONFLICT,
            "it is not waiting any more".into(),
        )),
    }
}

async fn retry(
    State(admin): Shared,
    LoggedIn(pubkey): LoggedIn,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let scheduler = admin.scheduler()?.context();
    let result = scheduler.retry(&id_of(&id)?, &pubkey).await;
    result.map_err(|e| ApiError(e.status, e.message))?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct NewBlock {
    target: String,
    #[serde(default)]
    reason: String,
}

fn target_of(text: &str) -> Result<Target, ApiError> {
    text.parse().map_err(|e| wrong(format!("{e}")))
}

async fn block(
    State(admin): Shared,
    _: LoggedIn,
    Json(new): Json<NewBlock>,
) -> Result<StatusCode, ApiError> {
    let target = target_of(&new.target)?;
    if matches!(&target, Target::Pubkey(pubkey) if admin.admins.contains(pubkey)) {
        return Err(wrong("this is an admin of the server"));
    }
    let reason: String = new.reason.trim().chars().take(MAX_REASON).collect();
    admin.server.blocks.add(Block {
        target,
        reason: Some(reason).filter(|reason| !reason.is_empty()),
        at: Timestamp::now().as_secs(),
    })?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct OldBlock {
    target: String,
}

async fn unblock(
    State(admin): Shared,
    _: LoggedIn,
    Json(old): Json<OldBlock>,
) -> Result<StatusCode, ApiError> {
    admin.server.blocks.remove(&target_of(&old.target)?)?;
    Ok(StatusCode::NO_CONTENT)
}
