//! The data that apps keep on the relay for their users (NIP-78).

mod common;

use std::time::Duration;

use common::*;
use iolite_server::config::Bytes;
use nostr::prelude::*;
use serde_json::{Value, json};

const PAGE: u64 = 4096;

fn sorted(mut ids: Vec<EventId>) -> Vec<EventId> {
    ids.sort();
    ids
}

/// What iolite asks for.
fn all_of(keys: &Keys) -> Value {
    json!({ "kinds": [78, 30078], "authors": [keys.public_key().to_hex()] })
}

#[tokio::test]
async fn keeps_the_data_of_a_key_without_an_inbox_for_it_alone() {
    let server = TestServer::start().await;
    let keys = Keys::generate();
    let mut anyone = Client::connect(&server).await;
    let (old, draft) = (
        record(&keys, now() - 400 * DAY),
        state(&keys, "draft", now()),
    );
    anyone.accepts(&old).await;
    anyone.accepts(&draft).await;

    let asks = [
        all_of(&keys),
        json!({ "kinds": [78, 30078] }),
        json!({ "kinds": [1, 78, 30078], "ids": [old.id, draft.id] }),
    ];
    let mut reader = Client::connect_as(&server, &keys).await;
    let mut outsider = Client::connect_as(&server, &Keys::generate()).await;
    for filter in asks {
        let anonymous = anyone.query(filter.clone()).await.unwrap_err();
        assert!(anonymous.starts_with("auth-required:"), "{anonymous}");
        let shown = outsider.query(filter.clone()).await.unwrap_or_default();
        assert!(shown.is_empty(), "{filter}");
        let found = reader.query(filter.clone()).await.unwrap();
        assert_eq!(sorted(found), sorted(vec![old.id, draft.id]), "{filter}");
    }
    let of_someone_else = outsider.query(all_of(&keys)).await.unwrap_err();
    assert!(of_someone_else.starts_with("restricted:"));

    // a filter that would show it next to what others can read, or that does not name it
    for mixed in [[78, 1059], [30078, 10050]] {
        let refused = reader.query(json!({ "kinds": mixed })).await.unwrap_err();
        assert!(refused.starts_with("restricted:"), "{refused}");
    }
    let by_id = json!({ "ids": [old.id] });
    assert!(anyone.query(by_id.clone()).await.is_err());
    assert_eq!(outsider.query(by_id).await, Ok(vec![]));

    for (client, count) in [(&mut outsider, 0), (&mut reader, 2)] {
        client
            .send(json!(["COUNT", "c", { "kinds": [78, 30078] }]))
            .await;
        assert_eq!(client.next().await[2]["count"], count);
    }
}

#[tokio::test]
async fn data_arrives_live_for_its_author_alone() {
    let server = TestServer::start().await;
    let keys = Keys::generate();
    let mut reader = Client::connect_as(&server, &keys).await;
    let mut outsider = Client::connect_as(&server, &Keys::generate()).await;
    for client in [&mut reader, &mut outsider] {
        client
            .send(json!(["REQ", "live", { "kinds": [78, 30078], "limit": 1 }]))
            .await;
        assert_eq!(client.next().await[0], "EOSE");
    }
    let new = record(&keys, now());
    Client::connect(&server).await.accepts(&new).await;
    assert_eq!(reader.next().await[2]["id"], json!(new.id));
    outsider.gets_nothing_for(Duration::from_millis(200)).await;
}

#[tokio::test]
async fn data_stays_and_what_was_deleted_does_not_come_back() {
    let server = TestServer::start().await;
    let keys = Keys::generate();
    let mut client = Client::connect_as(&server, &keys).await;
    let expiring = |at: u64| {
        let tags = [Tag::expiration(Timestamp::from(at))];
        sign(&keys, Kind::from(78), now(), tags)
    };
    let kept = record(&keys, now() - 100 * DAY);
    let (gone, draft) = (record(&keys, now()), state(&keys, "draft", now() - 9));
    for event in [&kept, &gone, &draft, &expiring(now() + DAY)] {
        client.accepts(event).await;
    }
    client.accepts(&data_deletion(&keys, &gone, now())).await;
    client
        .accepts(&data_deletion(&keys, &draft, now() - 5))
        .await;

    let years_later = Timestamp::from(now() + 1000 * DAY);
    let purged = server.relay.purge(years_later).await.unwrap();
    assert_eq!(purged, 1, "what expired, not the deletions");
    assert_eq!(client.query(all_of(&keys)).await, Ok(vec![kept.id]));

    // a device that did not hear of it is told that all is well, or it would say that its key is refused
    for event in [&gone, &draft, &kept] {
        let (accepted, message) = client.publish(event).await;
        assert!(accepted && message.starts_with("duplicate:"), "{message}");
    }
    assert_eq!(client.query(all_of(&keys)).await, Ok(vec![kept.id]));
    client.accepts(&state(&keys, "draft", now())).await;
}

#[tokio::test]
async fn a_deletion_may_come_before_the_data() {
    let server = TestServer::start().await;
    let keys = Keys::generate();
    let mut client = Client::connect_as(&server, &keys).await;
    let late = record(&keys, now());
    client.accepts(&data_deletion(&keys, &late, now())).await;
    client.accepts(&late).await;
    assert_eq!(client.query(all_of(&keys)).await, Ok(vec![]));

    // but not one that says nothing about data
    let stranger = Keys::generate();
    client
        .refuses(
            &deletion(&stranger, late.id),
            "blocked: you have no inbox here",
        )
        .await;
}

#[tokio::test]
async fn a_deletion_without_a_kind_stays_while_its_author_has_data() {
    let server = TestServer::start().await;
    let keys = Keys::generate();
    let mut client = Client::connect_as(&server, &keys).await;
    let (kept, gone) = (record(&keys, now()), record(&keys, now()));
    client.accepts(&kept).await;
    client.accepts(&gone).await;
    client.accepts(&deletion(&keys, gone.id)).await;

    let later = Timestamp::from(now() + 40 * DAY);
    assert_eq!(server.relay.purge(later).await.unwrap(), 0);
    client.accepts(&gone).await;
    assert_eq!(client.query(all_of(&keys)).await, Ok(vec![kept.id]));
}

#[tokio::test]
async fn nobody_else_deletes_data() {
    let server = TestServer::start().await;
    let (keys, other) = (Keys::generate(), Keys::generate());
    let mut client = Client::connect_as(&server, &keys).await;
    let (one, draft) = (record(&keys, now()), state(&keys, "draft", now()));
    client.accepts(&one).await;
    client.accepts(&draft).await;
    client.accepts(&data_deletion(&other, &one, now())).await;
    client.accepts(&data_deletion(&other, &draft, now())).await;
    let found = client.query(all_of(&keys)).await.unwrap();
    assert_eq!(sorted(found), sorted(vec![one.id, draft.id]));
}

#[tokio::test]
async fn a_newer_state_takes_the_place_of_the_one_before() {
    let server = TestServer::start().await;
    let keys = Keys::generate();
    let mut client = Client::connect_as(&server, &keys).await;
    let (first, second) = (
        state(&keys, "draft", now() - 9),
        state(&keys, "draft", now() - 5),
    );
    let other = state(&keys, "read", now() - 7);
    client.accepts(&second).await;
    client.accepts(&other).await;
    client.accepts(&first).await;
    let found = client.query(all_of(&keys)).await.unwrap();
    assert_eq!(sorted(found), sorted(vec![second.id, other.id]));

    let third = state(&keys, "draft", now());
    client.accepts(&third).await;
    let found = client.query(all_of(&keys)).await.unwrap();
    assert_eq!(sorted(found), sorted(vec![third.id, other.id]));
}

#[tokio::test]
async fn a_request_to_vanish_takes_the_data_along() {
    let server = TestServer::start().await;
    let keys = Keys::generate();
    let mut client = Client::connect_as(&server, &keys).await;
    let (one, draft) = (record(&keys, now() - 9), state(&keys, "draft", now() - 9));
    let new = record(&keys, now());
    for event in [&one, &draft, &new] {
        client.accepts(event).await;
    }
    client.accepts(&vanish(&keys, now() - 5, RELAY_URL)).await;
    assert_eq!(client.query(all_of(&keys)).await, Ok(vec![new.id]));
    client.accepts(&one).await;
    assert_eq!(client.query(all_of(&keys)).await, Ok(vec![new.id]));
}

#[tokio::test]
async fn data_and_messages_have_each_their_room() {
    let server = TestServer::start_with(|config| {
        config.relay.max_data_storage = Bytes(2 * PAGE);
    })
    .await;
    let (member, mut client) = server.member().await;
    let keys = Keys::generate();
    let (first, second) = (record(&keys, now()), record(&keys, now()));
    client.accepts(&first).await;
    client.accepts(&second).await;
    let full = "error: this relay is full, try again later";
    client.refuses(&record(&keys, now()), full).await;
    client.accepts(&wrap_for(member.public_key())).await;

    // its author can still make room, and nobody fills it with deletions of nothing
    let stranger = Keys::generate();
    let of_nothing = data_deletion(&stranger, &record(&stranger, now()), now());
    client.refuses(&of_nothing, full).await;
    client.accepts(&vanish(&keys, now(), RELAY_URL)).await;
    server.relay.purge(Timestamp::now()).await.unwrap();
    assert_eq!(server.relay.stored_data().count, 0);
    assert_eq!(server.relay.stored().count, 1);

    let other = Keys::generate();
    let one = record(&other, now());
    client.accepts(&one).await;
    client.accepts(&data_deletion(&other, &one, now())).await;
    server.relay.purge(Timestamp::now()).await.unwrap();
    assert_eq!(server.relay.stored_data().count, 1, "the deletion counts");

    // the count is there again after a restart
    drop(client);
    let data = server.stop().await;
    let server = TestServer::start_in(data, |_| {}).await;
    eventually(async || server.relay.stored_data().bytes == PAGE).await;
}

#[tokio::test]
async fn limits_the_data_of_an_address() {
    let server = TestServer::start_with(|config| {
        config.relay.data_bytes_per_address = Bytes(2 * PAGE);
    })
    .await;
    let (member, mut client) = server.member().await;
    for _ in 0..2 {
        client.accepts(&record(&Keys::generate(), now())).await;
    }
    let one_more = record(&Keys::generate(), now());
    client.refuses(&one_more, "rate-limited: slow down").await;
    client.accepts(&wrap_for(member.public_key())).await;
}
