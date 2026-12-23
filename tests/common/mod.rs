#![allow(dead_code)]

pub mod device;

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use iolite_server::config::Config;
use iolite_server::files::FileServer;
use iolite_server::relay::InboxRelay;
use iolite_server::turn::TurnServer;
use iolite_server::{Server, Timings};
use nostr::nips::nip44;
use nostr::prelude::*;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub const RELAY_URL: &str = "wss://iolite.example.com";
pub const DAY: u64 = 24 * 3600;

pub fn config(data_dir: &Path) -> Config {
    let mut config: Config = toml::from_str(include_str!("../../config.example.toml")).unwrap();
    config.data_dir = data_dir.into();
    config.listen = "127.0.0.1:0".parse().unwrap();
    config.relay.allow_private_callbacks = true;
    config.push.allow_private_endpoints = true;
    config.push.limits.subscriptions_per_minute = 1000;
    config
}

pub struct TestServer {
    pub addr: SocketAddr,
    pub relay: Arc<InboxRelay>,
    pub files: Option<Arc<FileServer>>,
    pub turn: Option<Arc<TurnServer>>,
    /// Who the requests to the scheduler are for.
    pub scheduler: Option<PublicKey>,
    pub data: Arc<TempDir>,
    stop: Option<oneshot::Sender<()>>,
    stopped: tokio::task::JoinHandle<()>,
}

impl TestServer {
    pub async fn start() -> Self {
        Self::start_with(|_| {}).await
    }

    pub async fn start_with(change: impl FnOnce(&mut Config)) -> Self {
        Self::start_in(Arc::new(tempfile::tempdir().unwrap()), change).await
    }

    pub async fn start_in(data: Arc<TempDir>, change: impl FnOnce(&mut Config)) -> Self {
        let mut config = config(data.path());
        change(&mut config);
        let mut timings = Timings::default();
        timings.callbacks.challenge = Duration::from_millis(500);
        timings.callbacks.request = Duration::from_millis(1000);
        timings.callbacks.answer_within = Duration::from_millis(500);
        timings.callbacks.suspend = Duration::from_millis(300);
        timings.files.silence = Duration::from_millis(500);
        let server = Server::open(config, timings).await.unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let (addr, relay) = (server.addr, server.relay.clone().unwrap());
        let scheduler = server.scheduler.as_ref();
        let (files, scheduler) = (server.files.clone(), scheduler.map(|s| s.keys.public_key()));
        let turn = server.turn.clone();
        let shutdown = async move {
            let _ = stopped.await;
        };
        Self {
            addr,
            relay,
            files,
            turn,
            scheduler,
            data,
            stop: Some(stop),
            stopped: tokio::spawn(async move { server.run(shutdown).await.unwrap() }),
        }
    }

    pub fn http(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    pub async fn stop(mut self) -> Arc<TempDir> {
        let _ = self.stop.take().unwrap().send(());
        (&mut self.stopped).await.unwrap();
        self.data.clone()
    }

    /// Someone with an inbox here, and a connection.
    pub async fn member(&self) -> (Keys, Client) {
        let keys = Keys::generate();
        let mut client = Client::connect(self).await;
        client
            .accepts(&inbox_list(&keys, now() - 10, &[RELAY_URL]))
            .await;
        (keys, client)
    }
}

pub struct Client {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    challenge: Option<String>,
}

impl Client {
    pub async fn connect(server: &TestServer) -> Self {
        Self::connect_to(server, "").await
    }

    pub async fn connect_to(server: &TestServer, path: &str) -> Self {
        let url = format!("ws://{}{path}", server.addr);
        let (socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        Self {
            socket,
            challenge: None,
        }
    }

    pub async fn connect_as(server: &TestServer, keys: &Keys) -> Self {
        let mut client = Self::connect(server).await;
        client.authenticate(keys).await;
        client
    }

    pub async fn send(&mut self, message: Value) {
        let text = Message::text(message.to_string());
        self.socket.send(text).await.unwrap();
    }

    /// Remembers the challenges on the way.
    pub async fn next(&mut self) -> Value {
        loop {
            let next = tokio::time::timeout(Duration::from_secs(5), self.socket.next()).await;
            let Message::Text(text) = next.expect("no answer").unwrap().unwrap() else {
                continue;
            };
            let message: Value = serde_json::from_str(&text).unwrap();
            if message[0] == "AUTH" {
                self.challenge = message[1].as_str().map(String::from);
                continue;
            }
            return message;
        }
    }

    pub async fn gets_nothing_for(&mut self, time: Duration) {
        let next = tokio::time::timeout(time, self.socket.next()).await;
        assert!(next.is_err(), "got {next:?}");
    }

    pub async fn authenticate(&mut self, keys: &Keys) {
        self.send(json!(["REQ", "auth", { "kinds": [1059] }])).await;
        let closed = self.next().await;
        assert!(
            closed[2].as_str().unwrap().starts_with("auth-required:"),
            "{closed}"
        );
        let challenge = self.challenge.clone().expect("no challenge");
        let tags = [
            Tag::parse(["relay", RELAY_URL]).unwrap(),
            Tag::parse(["challenge", &challenge]).unwrap(),
        ];
        let event = sign(keys, Kind::from(22242), now(), tags);
        self.send(json!(["AUTH", event])).await;
        let answer = self.next().await;
        assert_eq!(answer[2], true, "{answer}");
    }

    /// Whether the relay took `event`, and what it said.
    pub async fn publish(&mut self, event: &Event) -> (bool, String) {
        self.send(json!(["EVENT", event])).await;
        loop {
            let answer = self.next().await;
            if answer[0] == "OK" && answer[1] == event.id.to_hex() {
                return (
                    answer[2].as_bool().unwrap(),
                    answer[3].as_str().unwrap().into(),
                );
            }
        }
    }

    pub async fn accepts(&mut self, event: &Event) {
        let (accepted, message) = self.publish(event).await;
        assert!(accepted, "{message}");
    }

    pub async fn refuses(&mut self, event: &Event, reason: &str) {
        let (accepted, message) = self.publish(event).await;
        assert!(
            !accepted && message.starts_with(reason),
            "{accepted} {message}"
        );
    }

    /// The ids of the stored events, or why the relay gives none.
    pub async fn query(&mut self, filter: Value) -> Result<Vec<EventId>, String> {
        self.send(json!(["REQ", "query", filter])).await;
        let mut ids = Vec::new();
        let result = loop {
            let message = self.next().await;
            match message[0].as_str().unwrap() {
                "EVENT" => ids.push(Event::deserialize_id(&message[2])),
                "EOSE" => break Ok(ids),
                // what the query before this one left, once it had all the ids it asked for
                "CLOSED" if message[2] == "" => {}
                "CLOSED" => return Err(message[2].as_str().unwrap().into()),
                _ => panic!("{message}"),
            }
        };
        self.send(json!(["CLOSE", "query"])).await;
        result
    }
}

trait IdOf {
    fn deserialize_id(event: &Value) -> EventId;
}

impl IdOf for Event {
    fn deserialize_id(event: &Value) -> EventId {
        EventId::from_hex(event["id"].as_str().unwrap()).unwrap()
    }
}

pub fn now() -> u64 {
    Timestamp::now().as_secs()
}

pub fn sign(keys: &Keys, kind: Kind, at: u64, tags: impl IntoIterator<Item = Tag>) -> Event {
    sign_content(keys, kind, at, tags, "")
}

pub fn sign_content(
    keys: &Keys,
    kind: Kind,
    at: u64,
    tags: impl IntoIterator<Item = Tag>,
    content: &str,
) -> Event {
    let event = EventBuilder::new(kind, content).tags(tags);
    event
        .custom_created_at(Timestamp::from(at))
        .finalize(keys)
        .unwrap()
}

pub fn inbox_list(keys: &Keys, at: u64, relays: &[&str]) -> Event {
    let tags = relays
        .iter()
        .map(|relay| Tag::parse(["relay", relay]).unwrap());
    sign(keys, Kind::InboxRelays, at, tags)
}

pub fn wrap_for(recipient: PublicKey) -> Event {
    wrap_at(recipient, now() - 100).0
}

/// A wrap, and the throwaway key that signed it.
pub fn wrap_at(recipient: PublicKey, at: u64) -> (Event, Keys) {
    let keys = Keys::generate();
    let content = "x".repeat(500);
    let tags = [Tag::public_key(recipient)];
    (
        sign_content(&keys, Kind::GiftWrap, at, tags, &content),
        keys,
    )
}

/// One step of a call, as NIP-AC wraps it.
pub fn call_for(recipient: PublicKey, at: u64) -> Event {
    let tags = [Tag::public_key(recipient)];
    let content = "x".repeat(4000);
    sign_content(&Keys::generate(), Kind::from(21059), at, tags, &content)
}

/// Asks the scheduler to send `event` at `at`.
pub fn job(keys: &Keys, scheduler: &PublicKey, at: u64, event: &Event, relays: &[&str]) -> Event {
    let payload = json!({
        "job_id": Keys::generate().public_key().to_hex(),
        "schedule_at": at,
        "signed_event": event,
        "relays": relays,
    });
    let payload = payload.to_string();
    let secret = keys.secret_key();
    let content = nip44::encrypt(secret, scheduler, payload, nip44::Version::V2).unwrap();
    let tags = [
        Tag::public_key(*scheduler),
        Tag::parse(["encrypted"]).unwrap(),
    ];
    sign_content(keys, Kind::from(5905), now(), tags, &content)
}

pub fn deletion(keys: &Keys, id: EventId) -> Event {
    sign(keys, Kind::EventDeletion, now(), [Tag::event(id)])
}

pub fn vanish(keys: &Keys, at: u64, relay: &str) -> Event {
    sign(
        keys,
        Kind::RequestToVanish,
        at,
        [Tag::parse(["relay", relay]).unwrap()],
    )
}

pub fn subscription(keys: &Keys, d: &str, callback: &str, more: &[&[&str]]) -> Event {
    let filter = json!({ "kinds": [1059], "#p": [keys.public_key().to_hex()] }).to_string();
    subscription_for(keys, d, callback, &filter, more)
}

pub fn subscription_for(
    keys: &Keys,
    d: &str,
    callback: &str,
    filter: &str,
    more: &[&[&str]],
) -> Event {
    let tags: Vec<&[&str]> = vec![&["relay", RELAY_URL]];
    let mut tags: Vec<Tag> = tags
        .into_iter()
        .chain(more.iter().copied())
        .map(|t| Tag::parse(t.iter().copied()).unwrap())
        .collect();
    tags.push(Tag::parse(["d", d]).unwrap());
    tags.push(Tag::parse(["filter", filter]).unwrap());
    tags.push(Tag::parse(["callback", callback]).unwrap());
    sign(keys, Kind::from(30390), now(), tags)
}

pub async fn eventually<F: Future<Output = bool>>(mut check: impl FnMut() -> F) {
    for _ in 0..100 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    panic!("it never happened");
}

/// What an app keeps for its user, once.
pub fn record(keys: &Keys, at: u64) -> Event {
    let content = Keys::generate().public_key().to_hex();
    sign_content(keys, Kind::from(78), at, [], &content)
}

/// What an app keeps for its user under a name.
pub fn state(keys: &Keys, name: &str, at: u64) -> Event {
    let content = Keys::generate().public_key().to_hex();
    let tags = [Tag::identifier(name)];
    sign_content(keys, Kind::from(30078), at, tags, &content)
}

/// Names `event` by its id, or by its address when it has one, and its kind, as iolite does.
pub fn data_deletion(keys: &Keys, event: &Event, at: u64) -> Event {
    let target = match event.tags.identifier() {
        Some(name) => ["a".into(), format!("30078:{}:{name}", event.pubkey)],
        None => ["e".into(), event.id.to_hex()],
    };
    let kind = ["k".into(), event.kind.as_u16().to_string()];
    let tags = [target, kind].map(|tag| Tag::parse(tag).unwrap());
    sign(keys, Kind::EventDeletion, at, tags)
}
