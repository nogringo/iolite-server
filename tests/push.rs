mod common;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use common::device::Device;
use common::*;
use nostr::prelude::*;
use serde_json::{Value, json};
use tokio::sync::mpsc;

/// The push server of someone else, as NIP-9a wants it.
struct PushServer {
    callback: String,
    answers: Arc<Mutex<VecDeque<StatusCode>>>,
    received: mpsc::UnboundedReceiver<Value>,
}

#[derive(Clone)]
struct PushState {
    answers: Arc<Mutex<VecDeque<StatusCode>>>,
    received: mpsc::UnboundedSender<Value>,
}

impl PushServer {
    async fn start() -> Self {
        let (sender, received) = mpsc::unbounded_channel();
        let answers = Arc::<Mutex<VecDeque<StatusCode>>>::default();
        let state = PushState {
            answers: answers.clone(),
            received: sender,
        };
        let challenge = |Query(query): Query<Value>| async move {
            query["challenge"].as_str().unwrap_or_default().to_string()
        };
        async fn notify(
            State(state): State<PushState>,
            axum::Json(body): axum::Json<Value>,
        ) -> Response {
            let answer = state.answers.lock().unwrap().pop_front();
            let _ = state.received.send(body);
            answer.unwrap_or(StatusCode::OK).into_response()
        }
        let app = Router::new()
            .route("/n/me", get(challenge).post(notify))
            .route("/n/deaf", get(|| async { "ok" }))
            .route(
                "/n/slow",
                get(|| tokio::time::sleep(Duration::from_secs(3))),
            )
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let callback = format!("http://{}/n/me?a=1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            callback,
            answers,
            received,
        }
    }

    async fn next(&mut self) -> Value {
        let next = tokio::time::timeout(Duration::from_secs(5), self.received.recv()).await;
        next.expect("nothing came").unwrap()
    }

    async fn gets_nothing_for(&mut self, time: Duration) {
        let next = tokio::time::timeout(time, self.received.recv()).await;
        assert!(next.is_err(), "got {next:?}");
    }
}

/// What iolite does on a phone, until the callback.
async fn callback_of(server: &TestServer, device: &mut Device) -> String {
    let url = server.http("/push/v1/subscriptions");
    let request = reqwest::Client::new()
        .post(url)
        .json(&device.subscription());
    assert_eq!(request.send().await.unwrap().status(), 202);
    device.next().await.message["callback"]
        .as_str()
        .unwrap()
        .into()
}

#[tokio::test]
async fn a_message_wakes_the_phone_of_its_recipient() {
    let server = TestServer::start().await;
    let (keys, mut client) = server.member().await;
    let mut phone = Device::start().await;
    let callback = callback_of(&server, &mut phone).await;
    assert!(
        callback.starts_with("https://iolite.example.com/push/n/"),
        "{callback}"
    );

    // nothing answers at this address: the relay finds the push server in its own program
    client
        .accepts(&subscription(
            &keys,
            "phone",
            &callback,
            &[&["include_event"]],
        ))
        .await;
    let wrap = wrap_for(keys.public_key());
    client.accepts(&wrap).await;
    let event: Value = serde_json::from_str(&wrap.as_json()).unwrap();
    assert_eq!(phone.next().await.message, json!({ "event": event }));

    let (other, mut client) = server.member().await;
    client.accepts(&wrap_for(other.public_key())).await;
    phone.gets_nothing_for(Duration::from_millis(200)).await;
}

#[tokio::test]
async fn a_phone_that_left_ends_its_subscription() {
    let server = TestServer::start().await;
    let (keys, mut client) = server.member().await;
    let mut phone = Device::start().await;
    let callback = callback_of(&server, &mut phone).await;
    client
        .accepts(&subscription(&keys, "phone", &callback, &[]))
        .await;
    client.authenticate(&keys).await;
    let ask = json!({ "kinds": [30390] });
    assert_eq!(client.query(ask.clone()).await.unwrap().len(), 1);

    phone.answer_next(410);
    client.accepts(&wrap_for(keys.public_key())).await;
    phone.next().await;
    for _ in 0..50 {
        if client.query(ask.clone()).await.unwrap().is_empty() {
            let again = subscription(&keys, "phone", &callback, &[]);
            client
                .refuses(&again, "invalid: callback verification failed")
                .await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    panic!("the subscription is still there");
}

#[tokio::test]
async fn a_flood_wakes_the_phone_a_few_times() {
    let server = TestServer::start().await;
    let (keys, mut client) = server.member().await;
    let mut phone = Device::start().await;
    let callback = callback_of(&server, &mut phone).await;
    client
        .accepts(&subscription(
            &keys,
            "phone",
            &callback,
            &[&["include_event"]],
        ))
        .await;
    for _ in 0..200 {
        client.accepts(&wrap_for(keys.public_key())).await;
    }
    let messages = phone.drain(Duration::from_millis(500)).await;
    assert_eq!(
        messages.iter().filter(|m| m["event"].is_object()).count(),
        20
    );
    assert_eq!(messages.iter().filter(|m| m["sync"] == true).count(), 1);
}

#[tokio::test]
async fn another_push_server_gets_what_nip_9a_says() {
    let server = TestServer::start().await;
    let (keys, mut client) = server.member().await;
    let mut push = PushServer::start().await;
    client
        .accepts(&subscription(&keys, "a", &push.callback, &[]))
        .await;
    let wrap = wrap_for(keys.public_key());
    client.accepts(&wrap).await;
    let named = json!({ "id": wrap.id, "relay": "wss://iolite.example.com/" });
    assert_eq!(push.next().await, named);

    // a duplicate is not an arrival
    client.publish(&wrap).await;
    push.gets_nothing_for(Duration::from_millis(200)).await;
}

#[tokio::test]
async fn follows_what_the_subscription_asks() {
    let server = TestServer::start().await;
    let (keys, _) = server.member().await;
    let mut push = PushServer::start().await;
    let mut mine = Client::connect_as(&server, &keys).await;
    let mut sender = Client::connect(&server).await;

    let (ignored, pushed) = (wrap_for(keys.public_key()), wrap_for(keys.public_key()));
    let ignore = json!({ "authors": [ignored.pubkey] }).to_string();
    let asks: &[&[&str]] = &[&["ignore_self"], &["ignore", &ignore], &["include_event"]];
    mine.accepts(&subscription(&keys, "a", &push.callback, asks))
        .await;

    mine.accepts(&wrap_for(keys.public_key())).await;
    sender.accepts(&ignored).await;
    push.gets_nothing_for(Duration::from_millis(200)).await;
    sender.accepts(&pushed).await;
    assert_eq!(push.next().await["event"]["id"], json!(pushed.id));
}

#[tokio::test]
async fn refuses_a_subscription_that_cannot_work() {
    let server = TestServer::start().await;
    let (keys, mut client) = server.member().await;
    let push = PushServer::start().await;
    let callback = |path: &str| push.callback.replace("/n/me?a=1", path);

    let stranger = Keys::generate();
    let event = subscription(&stranger, "a", &push.callback, &[]);
    client
        .refuses(&event, "blocked: you have no inbox here")
        .await;
    for (path, reason) in [
        (
            "/n/deaf",
            "invalid: callback verification failed: the response is not the challenge",
        ),
        (
            "/n/none",
            "invalid: callback verification failed: answered 404",
        ),
        (
            "/n/slow",
            "invalid: callback verification failed: no answer",
        ),
    ] {
        let event = subscription(&keys, "a", &callback(path), &[]);
        client.refuses(&event, reason).await;
    }
    let unknown = subscription(&keys, "a", "https://iolite.example.com/push/n/abc", &[]);
    client
        .refuses(
            &unknown,
            "invalid: callback verification failed: unknown callback",
        )
        .await;
    let notes = subscription_for(&keys, "a", &push.callback, r#"{"kinds":[1]}"#, &[]);
    client
        .refuses(
            &notes,
            "invalid: this relay only pushes kinds 1059 and 21059",
        )
        .await;
    let broken = subscription_for(&keys, "a", &push.callback, "kinds", &[]);
    client
        .refuses(&broken, "invalid: the filter tag is not a filter")
        .await;
    let two = subscription(&keys, "a", &push.callback, &[&["callback", &push.callback]]);
    client
        .refuses(&two, "invalid: a subscription has one callback")
        .await;
    let mut elsewhere = subscription(&keys, "a", &push.callback, &[]);
    let tags = elsewhere
        .tags
        .iter()
        .filter(|t| t.kind() != "relay")
        .cloned()
        .collect::<Vec<_>>();
    elsewhere = sign(&keys, Kind::from(30390), now(), tags);
    client
        .refuses(
            &elsewhere,
            "invalid: the subscription does not name this relay",
        )
        .await;
}

#[tokio::test]
async fn a_callback_does_not_lead_into_the_network_of_the_server() {
    let server =
        TestServer::start_with(|config| config.relay.allow_private_callbacks = false).await;
    let (keys, mut client) = server.member().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    for (callback, reason) in [
        (
            format!("http://127.0.0.1:{port}/n"),
            "invalid: the callback cannot be used: not an https URL",
        ),
        (
            format!("https://127.0.0.1:{port}/n"),
            "invalid: the callback cannot be used: not a public address",
        ),
        (
            format!("https://localhost:{port}/n"),
            "invalid: callback verification failed: no answer",
        ),
    ] {
        client
            .refuses(&subscription(&keys, "a", &callback, &[]), reason)
            .await;
    }
    let connection = tokio::time::timeout(Duration::from_millis(300), listener.accept()).await;
    assert!(connection.is_err(), "it connected");
}

#[tokio::test]
async fn has_a_few_subscriptions_per_user() {
    let server = TestServer::start_with(|config| config.relay.subscriptions_per_pubkey = 2).await;
    let (keys, mut client) = server.member().await;
    let push = PushServer::start().await;
    for d in ["a", "b", "b"] {
        tokio::time::sleep(Duration::from_millis(1000)).await;
        client
            .accepts(&subscription(&keys, d, &push.callback, &[]))
            .await;
    }
    let third = subscription(&keys, "c", &push.callback, &[]);
    client
        .refuses(&third, "blocked: at most 2 push subscriptions")
        .await;
}

#[tokio::test]
async fn gives_a_failing_push_server_a_rest() {
    let server = TestServer::start().await;
    let (keys, mut client) = server.member().await;
    let mut push = PushServer::start().await;
    client
        .accepts(&subscription(&keys, "a", &push.callback, &[]))
        .await;

    push.answers
        .lock()
        .unwrap()
        .extend([StatusCode::INTERNAL_SERVER_ERROR; 3]);
    for _ in 0..3 {
        client.accepts(&wrap_for(keys.public_key())).await;
        push.next().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    client.accepts(&wrap_for(keys.public_key())).await;
    push.gets_nothing_for(Duration::from_millis(100)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    client.accepts(&wrap_for(keys.public_key())).await;
    push.next().await;
}

#[tokio::test]
async fn a_service_that_is_off_is_not_there() {
    let server = TestServer::start_with(|config| config.push.enabled = false).await;
    let answer = reqwest::get(server.http("/push/v1/info")).await.unwrap();
    assert_eq!(answer.status(), 404);
}

#[tokio::test]
async fn a_missing_apple_key_stops_only_apple_devices() {
    let server = TestServer::start_with(|config| {
        config.push.apns = toml::from_str(
            "team_id = \"ABCDE12345\"\nkey_id = \"KEY1234567\"\nkey_file = \"/nowhere/apns.p8\"\ntopics = [\"com.example.iolite\"]",
        )
        .ok();
        assert!(config.check_apns_keys().is_err());
    })
    .await;
    let info: Value = reqwest::get(server.http("/push/v1/info"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(info["vapid"].is_string());
    assert_eq!(info["apns"], json!([]));
}

#[tokio::test]
async fn a_call_wakes_the_phones_that_ask_for_it() {
    let server = TestServer::start().await;
    let (keys, mut client) = server.member().await;
    let (mut phone, mut tablet) = (Device::start().await, Device::start().await);
    let me = keys.public_key().to_hex();
    let with_calls = json!({ "kinds": [1059, 21059], "#p": [me] }).to_string();
    let callback = callback_of(&server, &mut phone).await;
    let include: &[&[&str]] = &[&["include_event"]];
    client
        .accepts(&subscription_for(
            &keys,
            "phone",
            &callback,
            &with_calls,
            include,
        ))
        .await;
    let callback = callback_of(&server, &mut tablet).await;
    client
        .accepts(&subscription(&keys, "tablet", &callback, include))
        .await;

    // an offer is too large for a push: the phone comes for it
    let call = call_for(keys.public_key(), now());
    client.accepts(&call).await;
    let push = phone.next().await;
    assert_eq!(
        push.message,
        json!({ "id": call.id, "relay": "wss://iolite.example.com/", "kind": 21059 })
    );
    assert_eq!(push.headers["ttl"], "60");
    let mut awake = Client::connect_as(&server, &keys).await;
    let ask = json!({ "kinds": [21059], "ids": [call.id] });
    assert_eq!(awake.query(ask).await, Ok(vec![call.id]));
    tablet.gets_nothing_for(Duration::from_millis(200)).await;
}
