use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use nostr::types::Timestamp;
use scheduler_dvm::admin::nip98;
use serde_json::json;

use super::{PATH, TurnServer};

pub fn router(turn: Arc<TurnServer>) -> Router {
    Router::new()
        .route(PATH, get(credentials).options(preflight))
        .layer(axum::middleware::map_response(allow_web_apps))
        .with_state(turn)
}

async fn preflight() -> Response {
    let headers = [
        (header::ACCESS_CONTROL_ALLOW_METHODS, "GET, OPTIONS"),
        (header::ACCESS_CONTROL_ALLOW_HEADERS, "Authorization, *"),
        (header::ACCESS_CONTROL_MAX_AGE, "86400"),
    ];
    (StatusCode::NO_CONTENT, headers).into_response()
}

async fn allow_web_apps(mut response: Response) -> Response {
    let all = HeaderValue::from_static("*");
    let headers = response.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, all);
    response
}

/// The `iceServers` of WebRTC, for who signs the request (NIP-98) and has an inbox here.
async fn credentials(State(turn): State<Arc<TurnServer>>, headers: HeaderMap) -> Response {
    let authorization = headers.get(header::AUTHORIZATION);
    let request = nip98::Request {
        authorization: authorization.and_then(|v| v.to_str().ok()),
        method: "GET",
        urls: std::slice::from_ref(&turn.url),
        body: b"",
        require_payload: false,
    };
    // Asked twice, it answers the same: there is no replay to guard against.
    let replay = nip98::ReplayGuard::default();
    let person = match nip98::verify(&request, Timestamp::now().as_secs(), &replay) {
        Ok(person) => person,
        Err(reason) => return (StatusCode::UNAUTHORIZED, reason).into_response(),
    };
    match turn.give(person).await {
        Ok(given) => {
            let answer = Json(json!({
                "iceServers": [{
                    "urls": turn.addresses(),
                    "username": given.username,
                    "credential": given.password,
                }],
                "ttl": given.lasts.as_secs(),
            }));
            ([(header::CACHE_CONTROL, "no-store")], answer).into_response()
        }
        Err(refusal) => refusal.into_response(),
    }
}
