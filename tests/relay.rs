mod common;

use std::time::Duration;

use common::*;
use iolite_server::backup;
use iolite_server::config::Bytes;
use nostr::prelude::*;
use serde_json::{Value, json};

#[tokio::test]
async fn a_message_needs_a_recipient_with_an_inbox() {
    let server = TestServer::start().await;
    let mut client = Client::connect(&server).await;
    let keys = Keys::generate();
    let me = keys.public_key();

    client
        .refuses(&wrap_for(me), "blocked: the recipient has no inbox here")
        .await;
    let elsewhere = inbox_list(&keys, now() - 20, &["wss://other.example.com"]);
    client
        .refuses(&elsewhere, "blocked: this list does not name this relay")
        .await;

    let here = inbox_list(
        &keys,
        now() - 10,
        &["wss://other.example.com", "wss://IOLITE.example.com/"],
    );
    client.accepts(&here).await;
    client.accepts(&wrap_for(me)).await;
    let note = sign_content(&keys, Kind::TextNote, now(), [], "hello");
    client
        .refuses(
            &note,
            "blocked: this relay only takes private messages and the data of apps",
        )
        .await;
}

#[tokio::test]
async fn an_inbox_ends_with_a_newer_list() {
    let server = TestServer::start().await;
    let (keys, mut client) = server.member().await;
    let wrap = wrap_for(keys.public_key());
    client.accepts(&wrap).await;

    client
        .accepts(&inbox_list(&keys, now() - 5, &["wss://other.example.com"]))
        .await;
    client
        .refuses(
            &wrap_for(keys.public_key()),
            "blocked: the recipient has no inbox here",
        )
        .await;
    let older = inbox_list(&keys, now() - 8, &[RELAY_URL]);
    client
        .refuses(&older, "blocked: a newer version is already here")
        .await;

    // the messages that were there can still be read and deleted
    client.authenticate(&keys).await;
    assert_eq!(
        client.query(json!({ "kinds": [1059] })).await,
        Ok(vec![wrap.id])
    );
    client.accepts(&deletion(&keys, wrap.id)).await;
    assert_eq!(client.query(json!({ "kinds": [1059] })).await, Ok(vec![]));
}

#[tokio::test]
async fn an_inbox_that_expires_takes_nothing_more() {
    let server = TestServer::start().await;
    let mut client = Client::connect(&server).await;
    let keys = Keys::generate();
    let tags = [
        Tag::parse(["relay", RELAY_URL]).unwrap(),
        Tag::expiration(Timestamp::from(now() + 1)),
    ];
    client
        .accepts(&sign(&keys, Kind::InboxRelays, now(), tags))
        .await;
    client.accepts(&wrap_for(keys.public_key())).await;
    tokio::time::sleep(Duration::from_millis(2100)).await;
    client
        .refuses(
            &wrap_for(keys.public_key()),
            "blocked: the recipient has no inbox here",
        )
        .await;
}

#[tokio::test]
async fn only_its_recipient_reads_a_message() {
    let server = TestServer::start().await;
    let (keys, mut sender) = server.member().await;
    let me = keys.public_key().to_hex();
    let wrap = wrap_for(keys.public_key());
    sender.accepts(&wrap).await;

    let asks = [
        json!({ "kinds": [1059], "#p": [me] }),
        json!({ "kinds": [1059] }),
        json!({ "#p": [me] }),
        json!({ "ids": [wrap.id] }),
        json!({ "kinds": [1, 4, 1059], "ids": [wrap.id] }),
        json!({}),
    ];
    let mut outsider = Client::connect_as(&server, &Keys::generate()).await;
    let mut reader = Client::connect_as(&server, &keys).await;
    for filter in asks {
        let anonymous = sender.query(filter.clone()).await.unwrap_err();
        assert!(
            anonymous.starts_with("auth-required:"),
            "{filter} {anonymous}"
        );
        let shown = outsider.query(filter.clone()).await.unwrap_or_default();
        assert!(shown.is_empty(), "{filter}");
        assert_eq!(
            reader.query(filter.clone()).await,
            Ok(vec![wrap.id]),
            "{filter}"
        );
    }

    let of_someone_else = outsider.query(json!({ "kinds": [1059], "#p": [me] })).await;
    assert!(of_someone_else.unwrap_err().starts_with("restricted:"));
    let mixed = json!([{ "kinds": [1059] }, { "kinds": [10050], "authors": [me] }]);
    reader
        .send(json!(["REQ", "both", mixed[0], mixed[1]]))
        .await;
    let kinds: Vec<Value> = [reader.next().await, reader.next().await]
        .map(|m| m[2]["kind"].clone())
        .into();
    assert!(
        kinds.contains(&json!(1059)) && kinds.contains(&json!(10050)),
        "{kinds:?}"
    );
}

#[tokio::test]
async fn a_count_tells_nothing_about_others() {
    let server = TestServer::start().await;
    let (keys, mut sender) = server.member().await;
    sender.accepts(&wrap_for(keys.public_key())).await;

    let ask = json!(["COUNT", "c", { "kinds": [1059] }]);
    sender.send(ask.clone()).await;
    assert_eq!(sender.next().await[0], "CLOSED");
    let mut outsider = Client::connect_as(&server, &Keys::generate()).await;
    outsider.send(ask.clone()).await;
    assert_eq!(outsider.next().await[2]["count"], 0);
    let mut reader = Client::connect_as(&server, &keys).await;
    reader.send(ask).await;
    assert_eq!(reader.next().await[2]["count"], 1);

    let neg = json!(["NEG-OPEN", "n", { "kinds": [1059] }, "6100000200"]);
    sender.send(neg.clone()).await;
    assert_eq!(sender.next().await[0], "NEG-ERR");
    reader.send(neg.clone()).await;
    let seen = reader.next().await;
    outsider.send(neg).await;
    let unseen = outsider.next().await;
    assert_eq!(
        (&seen[0], &unseen[0]),
        (&json!("NEG-MSG"), &json!("NEG-MSG"))
    );
    assert!(seen[2].as_str().unwrap().len() > unseen[2].as_str().unwrap().len());
}

#[tokio::test]
async fn a_message_arrives_live_for_its_recipient_alone() {
    let server = TestServer::start().await;
    let (keys, mut sender) = server.member().await;
    let (other, _) = server.member().await;
    let mut reader = Client::connect_as(&server, &keys).await;
    let mut outsider = Client::connect_as(&server, &other).await;
    for client in [&mut reader, &mut outsider] {
        client
            .send(json!(["REQ", "live", { "kinds": [1059] }]))
            .await;
        assert_eq!(client.next().await[0], "EOSE");
    }
    let wrap = wrap_for(keys.public_key());
    sender.accepts(&wrap).await;
    assert_eq!(reader.next().await[2]["id"], json!(wrap.id));
    outsider.gets_nothing_for(Duration::from_millis(200)).await;
}

#[tokio::test]
async fn the_recipient_deletes_a_message_for_good() {
    let server = TestServer::start().await;
    let (keys, mut client) = server.member().await;
    let (kept, gone) = (wrap_for(keys.public_key()), wrap_for(keys.public_key()));
    client.accepts(&kept).await;
    client.accepts(&gone).await;
    client.accepts(&deletion(&keys, gone.id)).await;

    let mut reader = Client::connect_as(&server, &keys).await;
    assert_eq!(
        reader.query(json!({ "kinds": [1059] })).await,
        Ok(vec![kept.id])
    );

    // the sender gets the same answer for both, and cannot tell which is gone
    let mut sender = Client::connect(&server).await;
    assert_eq!(sender.publish(&kept).await, sender.publish(&gone).await);
    assert_eq!(
        reader.query(json!({ "kinds": [1059] })).await,
        Ok(vec![kept.id])
    );
}

#[tokio::test]
async fn nobody_else_deletes_a_message() {
    let server = TestServer::start().await;
    let (keys, mut client) = server.member().await;
    let (wrap, throwaway) = wrap_at(keys.public_key(), now() - 100);
    client.accepts(&wrap).await;

    client
        .refuses(
            &deletion(&throwaway, wrap.id),
            "blocked: you have no inbox here",
        )
        .await;
    // even once the key that signed it has an inbox
    client
        .accepts(&inbox_list(&throwaway, now(), &[RELAY_URL]))
        .await;
    client.accepts(&deletion(&throwaway, wrap.id)).await;
    client
        .accepts(&vanish(&throwaway, now(), "ALL_RELAYS"))
        .await;

    let mut reader = Client::connect_as(&server, &keys).await;
    assert_eq!(
        reader.query(json!({ "kinds": [1059] })).await,
        Ok(vec![wrap.id]),
        "still there"
    );
}

#[tokio::test]
async fn a_list_that_was_deleted_does_not_come_back() {
    let server = TestServer::start().await;
    let (keys, mut client) = server.member().await;
    let list = inbox_list(&keys, now() - 9, &[RELAY_URL, "wss://other.example.com"]);
    client.accepts(&list).await;
    let address = Tag::parse(["a", &format!("10050:{}:", keys.public_key())]).unwrap();
    client
        .accepts(&sign(&keys, Kind::EventDeletion, now() - 5, [address]))
        .await;

    assert_eq!(client.query(json!({ "kinds": [10050] })).await, Ok(vec![]));
    client.refuses(&list, "blocked: it was deleted").await;
    client
        .refuses(
            &wrap_for(keys.public_key()),
            "blocked: the recipient has no inbox here",
        )
        .await;
    client
        .accepts(&inbox_list(&keys, now(), &[RELAY_URL]))
        .await;
}

#[tokio::test]
async fn a_request_to_vanish_deletes_all_until_its_date() {
    let server = TestServer::start().await;
    let (keys, mut client) = server.member().await;
    let (wrap, _) = wrap_at(keys.public_key(), now() - 100);
    client.accepts(&wrap).await;

    let elsewhere = vanish(&keys, now() - 5, "wss://other.example.com");
    client
        .refuses(&elsewhere, "invalid: the request does not name this relay")
        .await;
    client.accepts(&vanish(&keys, now() - 5, RELAY_URL)).await;
    assert_eq!(client.query(json!({ "kinds": [10050] })).await, Ok(vec![]));

    // someone who vanished can come back, without what was there
    client
        .refuses(
            &inbox_list(&keys, now() - 6, &[RELAY_URL]),
            "blocked: it was deleted",
        )
        .await;
    client
        .accepts(&inbox_list(&keys, now() - 1, &[RELAY_URL]))
        .await;
    client
        .refuses(
            &wrap,
            "blocked: the recipient deleted everything up to that date",
        )
        .await;
    let (new, _) = wrap_at(keys.public_key(), now());
    client.accepts(&new).await;
    client.authenticate(&keys).await;
    assert_eq!(
        client.query(json!({ "kinds": [1059] })).await,
        Ok(vec![new.id])
    );
}

#[tokio::test]
async fn a_request_to_vanish_is_not_kept_for_nothing() {
    let server = TestServer::start().await;
    let keys = Keys::generate();
    let mut client = Client::connect_as(&server, &keys).await;
    client.accepts(&vanish(&keys, now(), RELAY_URL)).await;
    assert_eq!(client.query(json!({ "kinds": [62] })).await, Ok(vec![]));
}

#[tokio::test]
async fn refuses_a_message_with_a_wrong_date_or_two_recipients() {
    let server = TestServer::start().await;
    let (keys, mut client) = server.member().await;
    let at = |at| wrap_at(keys.public_key(), at).0;
    client.accepts(&at(now() - 29 * DAY)).await;
    client
        .refuses(
            &at(now() - 31 * DAY),
            "invalid: too old, this relay keeps messages for 30 days",
        )
        .await;
    client.accepts(&at(now() + 60)).await;
    client
        .refuses(&at(now() + 3600), "invalid: dated in the future")
        .await;

    let both = [
        Tag::public_key(keys.public_key()),
        Tag::public_key(Keys::generate().public_key()),
    ];
    let wrap = sign(&Keys::generate(), Kind::GiftWrap, now(), both);
    client
        .refuses(
            &wrap,
            "blocked: GiftWrap must contain exactly one recipient",
        )
        .await;
}

#[tokio::test]
async fn takes_the_largest_message_of_nip_44() {
    let server = TestServer::start().await;
    let (keys, mut client) = server.member().await;
    let wrap = |size: usize| {
        let tags = [Tag::public_key(keys.public_key())];
        sign_content(
            &Keys::generate(),
            Kind::GiftWrap,
            now(),
            tags,
            &"x".repeat(size),
        )
    };
    client.accepts(&wrap(87_472)).await;
    client.refuses(&wrap(100_000), "blocked: event size").await;
}

#[tokio::test]
async fn forgets_what_is_past_its_time() {
    let server = TestServer::start().await;
    let (keys, mut client) = server.member().await;
    let me = keys.public_key();
    let expiring = |at: u64| {
        let tags = [Tag::public_key(me), Tag::expiration(Timestamp::from(at))];
        sign(&Keys::generate(), Kind::GiftWrap, now(), tags)
    };
    let (old, recent) = (wrap_at(me, now() - 20 * DAY).0, wrap_at(me, now()).0);
    let (soon, later) = (expiring(now() + DAY), expiring(now() + 25 * DAY));
    let deleted = wrap_for(me);
    for event in [&old, &recent, &soon, &later, &deleted] {
        client.accepts(event).await;
    }
    client.accepts(&deletion(&keys, deleted.id)).await;

    let mut reader = Client::connect_as(&server, &keys).await;
    let after = |days: u64| Timestamp::from(now() + days * DAY);
    assert_eq!(server.relay.purge(Timestamp::now()).await.unwrap(), 0);
    assert_eq!(
        server.relay.purge(after(11)).await.unwrap(),
        2,
        "the old one and the one that expired"
    );
    let mut left = reader.query(json!({ "kinds": [1059] })).await.unwrap();
    left.sort();
    let mut expected = vec![recent.id, later.id];
    expected.sort();
    assert_eq!(left, expected);

    assert_eq!(
        server.relay.purge(after(31)).await.unwrap(),
        3,
        "the rest, and the deletion"
    );
    assert_eq!(reader.query(json!({ "kinds": [5] })).await, Ok(vec![]));
    let list = reader.query(json!({ "kinds": [10050] })).await.unwrap();
    assert_eq!(list.len(), 1, "the inbox stays");
}

#[tokio::test]
async fn slows_down_an_address() {
    let server = TestServer::start_with(|config| {
        config.relay.events_burst = 5;
        config.relay.events_per_second = 1;
    })
    .await;
    let (keys, mut client) = server.member().await;
    for _ in 0..4 {
        client.accepts(&wrap_for(keys.public_key())).await;
    }
    // on another connection too
    let mut other = Client::connect(&server).await;
    other
        .refuses(&wrap_for(keys.public_key()), "rate-limited: slow down")
        .await;
}

async fn information(server: &TestServer) -> Value {
    let http = reqwest::Client::new();
    let document = http
        .get(server.http("/"))
        .header("accept", "application/nostr+json");
    document.send().await.unwrap().json().await.unwrap()
}

#[tokio::test]
async fn names_its_operator_only_when_asked_to() {
    let admin = Keys::generate().public_key().to_hex();
    let server = TestServer::start_with(|config| config.admins = vec![admin]).await;
    let document = information(&server).await;
    assert!(document.get("pubkey").is_none() && document.get("contact").is_none());

    let operator = Keys::generate().public_key();
    let npub = operator.to_bech32().unwrap();
    let server = TestServer::start_with(|config| config.operator = Some(npub)).await;
    assert_eq!(information(&server).await["pubkey"], operator.to_hex());
}

#[tokio::test]
async fn has_an_icon_that_web_apps_can_read() {
    let server = TestServer::start().await;
    let document = information(&server).await;
    assert_eq!(document["icon"], "https://iolite.example.com/icon.png");
    let icon = reqwest::get(server.http("/icon.png")).await.unwrap();
    assert_eq!(icon.status(), 200);
    assert_eq!(icon.headers()["content-type"], "image/png");
    assert_eq!(icon.headers()["access-control-allow-origin"], "*");
    let icon = icon.bytes().await.unwrap();
    assert!(icon.starts_with(b"\x89PNG\r\n\x1a\n"));
}

#[tokio::test]
async fn says_what_it_is() {
    let server = TestServer::start().await;
    let http = reqwest::Client::new();
    let document = http
        .get(server.http("/"))
        .header("accept", "application/nostr+json");
    let answer = document.send().await.unwrap();
    assert_eq!(answer.headers()["access-control-allow-origin"], "*");
    let document: Value = answer.json().await.unwrap();
    assert_eq!(document["limitation"]["restricted_writes"], true);
    assert!(
        document["supported_nips"]
            .as_array()
            .unwrap()
            .contains(&json!("9a"))
    );

    let page = http
        .get(server.http("/"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        page.contains("wss://iolite.example.com")
            && page.contains("https://iolite.example.com/push")
    );
    assert_eq!(
        http.get(server.http("/healthz"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        http.get(server.http("/metrics"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
}

#[tokio::test]
async fn keeps_its_data_over_a_restart_and_a_backup() {
    let server = TestServer::start().await;
    let (keys, mut client) = server.member().await;
    let wrap = wrap_for(keys.public_key());
    client.accepts(&wrap).await;
    drop(client);

    let backup = backup::save(server.data.path()).await.unwrap();
    assert_eq!(backup.events, 1, "the inbox, not the message");

    let data = server.stop().await;
    let server = TestServer::start_in(data, |_| {}).await;
    let mut client = Client::connect_as(&server, &keys).await;
    assert_eq!(
        client.query(json!({ "kinds": [1059] })).await,
        Ok(vec![wrap.id])
    );
    let over_data = backup::restore(&backup.text, server.data.path()).await;
    assert!(over_data.is_err());

    let data = std::sync::Arc::new(tempfile::tempdir().unwrap());
    let cut = backup.text.lines().next().unwrap();
    assert!(backup::restore(cut, data.path()).await.is_err());
    backup::restore(&backup.text, data.path()).await.unwrap();
    let server = TestServer::start_in(data, |_| {}).await;
    let mut client = Client::connect_as(&server, &keys).await;
    assert_eq!(client.query(json!({ "kinds": [1059] })).await, Ok(vec![]));
    client.accepts(&wrap).await;
}

#[tokio::test]
async fn limits_the_bytes_of_an_address_and_of_a_recipient() {
    let page = 4096;
    let server = TestServer::start_with(|config| {
        config.relay.bytes_per_address = Bytes(5 * page);
        config.relay.bytes_per_recipient = Bytes(3 * page);
    })
    .await;
    let (alice, mut client) = server.member().await;
    let (bob, _) = server.member().await;
    for _ in 0..3 {
        client.accepts(&wrap_for(alice.public_key())).await;
    }
    let one_more = wrap_for(alice.public_key());
    client.refuses(&one_more, "rate-limited: slow down").await;

    // what Alice could not get was not counted for the address
    for _ in 0..2 {
        client.accepts(&wrap_for(bob.public_key())).await;
    }
    let one_more = wrap_for(bob.public_key());
    client.refuses(&one_more, "rate-limited: slow down").await;
}

#[tokio::test]
async fn refuses_messages_before_the_store_is_full() {
    let server = TestServer::start_with(|config| config.relay.max_storage = Bytes(2 * 4096)).await;
    let (keys, mut client) = server.member().await;
    let first = wrap_for(keys.public_key());
    client.accepts(&first).await;
    client.accepts(&wrap_for(keys.public_key())).await;
    let third = wrap_for(keys.public_key());
    let full = "error: this relay is full, try again later";
    client.refuses(&third, full).await;

    client.accepts(&deletion(&keys, first.id)).await;
    server.relay.purge(Timestamp::now()).await.unwrap();
    assert_eq!(server.relay.stored().count, 1);
    client.accepts(&third).await;
    client.refuses(&wrap_for(keys.public_key()), full).await;

    // the count is there again after a restart
    drop(client);
    let data = server.stop().await;
    let server = TestServer::start_in(data, |_| {}).await;
    eventually(async || server.relay.stored().count == 2).await;
}

#[tokio::test]
async fn a_call_stays_for_who_wakes_up_and_never_on_the_disk() {
    let server = TestServer::start().await;
    let (keys, mut caller) = server.member().await;
    let me = keys.public_key().to_hex();
    let call = call_for(keys.public_key(), now());
    let message = wrap_for(keys.public_key());
    caller.accepts(&message).await;
    caller.accepts(&call).await;
    let (accepted, answer) = caller.publish(&call).await;
    assert!(accepted && answer.starts_with("duplicate:"), "{answer}");

    let ask = json!({ "kinds": [21059], "#p": [me] });
    let anonymous = caller.query(ask.clone()).await.unwrap_err();
    assert!(anonymous.starts_with("auth-required:"), "{anonymous}");
    let mut outsider = Client::connect_as(&server, &Keys::generate()).await;
    let refused = outsider.query(ask.clone()).await.unwrap_err();
    assert!(refused.starts_with("restricted:"), "{refused}");
    let by_id = json!({ "kinds": [21059], "ids": [call.id] });
    assert_eq!(outsider.query(by_id.clone()).await, Ok(vec![]));

    let mut phone = Client::connect_as(&server, &keys).await;
    assert_eq!(phone.query(ask.clone()).await, Ok(vec![call.id]));
    assert_eq!(phone.query(by_id).await, Ok(vec![call.id]));
    let messages = phone.query(json!({ "kinds": [1059] })).await;
    assert_eq!(messages, Ok(vec![message.id]));
    let mut both = phone
        .query(json!({ "kinds": [1059, 21059] }))
        .await
        .unwrap();
    both.sort();
    let mut all = vec![call.id, message.id];
    all.sort();
    assert_eq!(both, all);

    let data = server.stop().await;
    let server = TestServer::start_in(data, |_| {}).await;
    let mut phone = Client::connect_as(&server, &keys).await;
    assert_eq!(phone.query(ask).await, Ok(vec![]));
}

#[tokio::test]
async fn a_call_reaches_who_listens() {
    let server = TestServer::start().await;
    let (keys, mut caller) = server.member().await;
    let mut phone = Client::connect_as(&server, &keys).await;
    phone
        .send(json!(["REQ", "calls", { "kinds": [21059] }]))
        .await;
    assert_eq!(phone.next().await, json!(["EOSE", "calls"]));
    let call = call_for(keys.public_key(), now());
    caller.accepts(&call).await;
    assert_eq!(phone.next().await[2]["id"], json!(call.id));
}

#[tokio::test]
async fn a_call_is_for_now_and_for_someone_here() {
    let server = TestServer::start().await;
    let (keys, mut caller) = server.member().await;
    let old = call_for(keys.public_key(), now() - 61);
    caller.refuses(&old, "invalid: too old for a call").await;
    let elsewhere = call_for(Keys::generate().public_key(), now());
    caller
        .refuses(&elsewhere, "blocked: the recipient has no inbox here")
        .await;
}
