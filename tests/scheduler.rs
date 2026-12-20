mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use iolite_server::backup;
use iolite_server::config::Bytes;
use nostr::prelude::*;
use serde_json::{Value, json};

async fn arrives(server: &TestServer, keys: &Keys, wrap: &Event) {
    let mut client = Client::connect_as(server, keys).await;
    for _ in 0..80 {
        if client.query(json!({ "kinds": [1059] })).await == Ok(vec![wrap.id]) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the message did not arrive");
}

/// The public address of the server is one that nothing can reach.
#[tokio::test]
async fn a_message_to_send_later_arrives_on_this_server() {
    let server = TestServer::start().await;
    let (alice, _) = server.member().await;
    let scheduler = server.scheduler.unwrap();
    let wrap = wrap_at(alice.public_key(), now() + 2).0;
    // some clients add the last slash
    let mut sender = Client::connect_to(&server, "/scheduler/").await;
    let request = job(
        &Keys::generate(),
        &scheduler,
        now() + 2,
        &wrap,
        &[RELAY_URL],
    );
    sender.accepts(&request).await;

    let mut client = Client::connect_as(&server, &alice).await;
    assert_eq!(client.query(json!({ "kinds": [1059] })).await, Ok(vec![]));
    arrives(&server, &alice, &wrap).await;
}

#[tokio::test]
async fn is_apart_from_the_inbox_relay() {
    let server = TestServer::start().await;
    let (alice, mut inbox) = server.member().await;
    let scheduler = server.scheduler.unwrap();
    let wrap = wrap_for(alice.public_key());
    let request = job(
        &Keys::generate(),
        &scheduler,
        now() + 60,
        &wrap,
        &[RELAY_URL],
    );
    inbox
        .refuses(&request, "blocked: this relay only takes private messages")
        .await;
    let mut sender = Client::connect_to(&server, "/scheduler").await;
    let (accepted, _) = sender.publish(&wrap).await;
    assert!(!accepted, "a message goes to the inbox relay");

    let http = reqwest::Client::new();
    let document = http.get(server.http("/scheduler"));
    let document = document.header("accept", "application/nostr+json");
    let document: Value = document.send().await.unwrap().json().await.unwrap();
    assert_eq!(document["self"], scheduler.to_hex());
}

#[tokio::test]
async fn limits_the_bytes_of_an_address() {
    let server =
        TestServer::start_with(|config| config.scheduler.bytes_per_address = Bytes(6000)).await;
    let (alice, _) = server.member().await;
    let scheduler = server.scheduler.unwrap();
    let mut sender = Client::connect_to(&server, "/scheduler").await;
    let request = || {
        let wrap = wrap_for(alice.public_key());
        let keys = Keys::generate();
        job(&keys, &scheduler, now() + 60, &wrap, &[RELAY_URL])
    };
    let size = request().as_json().len();
    assert!((2000..3000).contains(&size), "{size}");
    sender.accepts(&request()).await;
    sender.accepts(&request()).await;
    sender.refuses(&request(), "rate-limited: slow down").await;
}

#[tokio::test]
async fn a_message_to_send_later_survives_a_restart_and_a_backup() {
    let server = TestServer::start().await;
    let (alice, inbox) = server.member().await;
    let scheduler = server.scheduler.unwrap();
    let wrap = wrap_at(alice.public_key(), now() + 5).0;
    let mut sender = Client::connect_to(&server, "/scheduler").await;
    let request = job(
        &Keys::generate(),
        &scheduler,
        now() + 5,
        &wrap,
        &[RELAY_URL],
    );
    sender.accepts(&request).await;
    drop((inbox, sender));
    let backup = backup::save(server.data.path()).await.unwrap();
    assert_eq!(backup.events, 2, "the inbox and the request");

    let data = server.stop().await;
    let restarted = TestServer::start_in(data, |_| {}).await;
    assert_eq!(restarted.scheduler, Some(scheduler));

    let data = Arc::new(tempfile::tempdir().unwrap());
    backup::restore(&backup.text, data.path()).await.unwrap();
    let restored = TestServer::start_in(data, |_| {}).await;
    assert_eq!(restored.scheduler, Some(scheduler));
    for server in [restarted, restored] {
        arrives(&server, &alice, &wrap).await;
    }
}

#[tokio::test]
async fn can_be_turned_off() {
    let server = TestServer::start_with(|config| {
        config.scheduler.enabled = false;
        config.files.enabled = false;
    })
    .await;
    for path in ["/scheduler", "/upload"] {
        let answer = reqwest::get(server.http(path)).await.unwrap();
        assert_eq!(answer.status(), 404, "{path}");
    }
    let health = reqwest::get(server.http("/healthz")).await.unwrap();
    assert_eq!(health.status(), 200);
}
