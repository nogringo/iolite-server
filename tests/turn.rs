mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::*;
use iolite_server::config::{Bytes, Config};
use nostr::prelude::*;
use serde_json::Value;
use tokio::net::{TcpStream, UdpSocket};
use turn::client::{Client as TurnClient, ClientConfig};
use turn::stream::StreamConn;
use webrtc_util::conn::Conn;

const URL: &str = "https://iolite.example.com/turn";
const BRIEFLY: Duration = Duration::from_millis(300);

type Socket = Arc<dyn Conn + Send + Sync>;

/// Each test has its own ports, from `first`.
async fn server(first: u16, change: impl FnOnce(&mut Config)) -> TestServer {
    TestServer::start_with(|config| {
        config.turn.enabled = true;
        config.turn.listen = "127.0.0.1:0".parse().unwrap();
        config.turn.address = Some("127.0.0.1".parse().unwrap());
        config.turn.ports = format!("{first}-{}", first + 49).parse().unwrap();
        config.turn.allow_private_peers = true;
        change(config);
    })
    .await
}

async fn ask(server: &TestServer, keys: &Keys, url: &str) -> reqwest::Response {
    let tags = [["u", url], ["method", "GET"]].map(|tag| Tag::parse(tag).unwrap());
    let event = sign(keys, Kind::HttpAuth, now(), tags);
    let token = format!("Nostr {}", STANDARD.encode(event.as_json()));
    let request = reqwest::Client::new().get(server.http("/turn"));
    request.header("authorization", token).send().await.unwrap()
}

/// The username and the password given to `keys`.
async fn credentials(server: &TestServer, keys: &Keys) -> (String, String) {
    let answer: Value = ask(server, keys, URL).await.json().await.unwrap();
    let given = |name: &str| {
        let value = answer["iceServers"][0][name].as_str();
        value.unwrap_or_else(|| panic!("{answer}")).to_string()
    };
    (given("username"), given("credential"))
}

async fn socket(server: &TestServer, over_tcp: bool) -> Socket {
    let to = server.turn.as_ref().unwrap().local;
    if !over_tcp {
        return Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    }
    let stream = TcpStream::connect(to).await.unwrap();
    let local = stream.local_addr().unwrap();
    Arc::new(StreamConn::new(stream, local, to))
}

struct Device {
    client: TurnClient,
    relay: Box<dyn Conn + Send + Sync>,
}

impl Device {
    async fn open(
        server: &TestServer,
        (username, password): &(String, String),
        over_tcp: bool,
    ) -> Result<Self, turn::Error> {
        let to = server.turn.as_ref().unwrap().local.to_string();
        let config = ClientConfig {
            stun_serv_addr: to.clone(),
            turn_serv_addr: to,
            username: username.clone(),
            password: password.clone(),
            realm: String::new(),
            software: String::new(),
            rto_in_ms: 0,
            conn: socket(server, over_tcp).await,
            vnet: None,
        };
        let client = TurnClient::new(config).await?;
        client.listen().await?;
        let relay = Box::new(client.allocate().await?);
        Ok(Self { client, relay })
    }

    fn address(&self) -> SocketAddr {
        self.relay.local_addr().unwrap()
    }

    async fn close(self) {
        self.relay.close().await.unwrap();
        self.client.close().await.unwrap();
    }
}

async fn received(socket: &(impl Conn + ?Sized)) -> Option<(Vec<u8>, SocketAddr)> {
    let mut buf = [0; 2000];
    let next = tokio::time::timeout(BRIEFLY, socket.recv_from(&mut buf)).await;
    let (size, from) = next.ok()?.unwrap();
    Some((buf[..size].to_vec(), from))
}

/// Until the server has `count` relays open.
async fn has_relays(server: &TestServer, count: usize) {
    let turn = server.turn.as_ref().unwrap();
    for _ in 0..100 {
        if turn.relays().0 == count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{} relays, not {count}", turn.relays().0);
}

#[tokio::test]
async fn gives_credentials_to_who_has_an_inbox() {
    let server = server(42000, |_| {}).await;
    let (alice, _client) = server.member().await;
    let answer = ask(&server, &alice, URL).await;
    assert_eq!(answer.status(), 200);
    assert_eq!(answer.headers()["access-control-allow-origin"], "*");
    assert_eq!(answer.headers()["cache-control"], "no-store");
    let answer: Value = answer.json().await.unwrap();
    let port = server.turn.as_ref().unwrap().local.port();
    let address = format!("turn:iolite.example.com:{port}");
    let urls = ["udp", "tcp"].map(|over| format!("{address}?transport={over}"));
    assert_eq!(answer["iceServers"][0]["urls"], serde_json::json!(urls));
    assert!(answer["ttl"].as_u64().unwrap() > 60);
    let text = answer.to_string();
    assert!(!text.contains(&alice.public_key().to_hex()), "{text}");

    let stranger = ask(&server, &Keys::generate(), URL).await;
    assert_eq!(stranger.status(), 403);
    let elsewhere = ask(&server, &alice, "https://other.example.com/turn").await;
    assert_eq!(elsewhere.status(), 401);
    let unsigned = reqwest::get(server.http("/turn")).await.unwrap();
    assert_eq!(unsigned.status(), 401);

    let preflight = reqwest::Client::new().request(reqwest::Method::OPTIONS, server.http("/turn"));
    let preflight = preflight.send().await.unwrap();
    let allowed = preflight.headers()["access-control-allow-headers"].to_str();
    assert!(allowed.unwrap().contains("Authorization"));
}

#[tokio::test]
async fn the_relay_says_where_to_ask() {
    let information = async |server: &TestServer| {
        let request = reqwest::Client::new().get(server.http("/"));
        let request = request.header("accept", "application/nostr+json");
        let answer = request.send().await.unwrap();
        answer.json::<Value>().await.unwrap()
    };
    let with = server(42050, |_| {}).await;
    assert_eq!(information(&with).await["turn"], URL);
    let without = TestServer::start().await;
    assert_eq!(information(&without).await["turn"], Value::Null);
    let asked = ask(&without, &Keys::generate(), URL).await;
    assert_eq!(asked.status(), 404);
}

#[tokio::test]
async fn carries_a_call_over_udp_and_over_tcp() {
    let server = server(42100, |_| {}).await;
    let (alice, _client) = server.member().await;
    let credentials = credentials(&server, &alice).await;
    let bob = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let bob_address = bob.local_addr().unwrap();
    for over_tcp in [false, true] {
        let device = Device::open(&server, &credentials, over_tcp).await.unwrap();
        has_relays(&server, 1).await;
        // The first goes before the channel is bound, the others through it.
        for size in [1, 5, 1200] {
            let packet = vec![size as u8; size];
            device.relay.send_to(&packet, bob_address).await.unwrap();
            let (came, from) = received(&bob).await.expect("nothing came to bob");
            assert_eq!((came, from), (packet.clone(), device.address()));
            bob.send_to(&packet, from).await.unwrap();
            let (came, from) = received(&*device.relay).await.expect("nothing came back");
            assert_eq!((came, from), (packet, bob_address));
        }
        device.close().await;
        has_relays(&server, 0).await;
    }
    assert!(server.turn.as_ref().unwrap().carried() > 4800);
}

#[tokio::test]
async fn two_relays_reach_each_other_and_nothing_private() {
    let server = server(42150, |config| config.turn.allow_private_peers = false).await;
    let ((alice, _a), (bob, _b)) = (server.member().await, server.member().await);
    let hers = credentials(&server, &alice).await;
    let his = credentials(&server, &bob).await;
    let alice = Device::open(&server, &hers, true).await.unwrap();
    let bob = Device::open(&server, &his, false).await.unwrap();

    // As a NAT, a relay only lets in who its device wrote to.
    alice.relay.send_to(b"lost", bob.address()).await.unwrap();
    assert_eq!(received(&*bob.relay).await, None);
    bob.relay.send_to(b"hello", alice.address()).await.unwrap();
    let hello = received(&*alice.relay).await.unwrap();
    assert_eq!(hello, (b"hello".to_vec(), bob.address()));
    alice.relay.send_to(b"hi", bob.address()).await.unwrap();
    let hi = received(&*bob.relay).await.unwrap();
    assert_eq!(hi, (b"hi".to_vec(), alice.address()));

    let inside = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = inside.local_addr().unwrap();
    alice.relay.send_to(b"who is there", address).await.unwrap();
    assert_eq!(received(&inside).await, None);
    inside.send_to(b"me", alice.address()).await.unwrap();
    assert_eq!(received(&*alice.relay).await, None);
}

#[tokio::test]
async fn opens_nothing_without_a_credential() {
    let server = server(42200, |_| {}).await;
    let (alice, _client) = server.member().await;
    let (username, password) = credentials(&server, &alice).await;
    let wrong = (username.clone(), "0".repeat(32));
    let unknown = ("0".repeat(32), password.clone());
    for over_tcp in [false, true] {
        assert!(Device::open(&server, &wrong, over_tcp).await.is_err());
        assert!(Device::open(&server, &unknown, over_tcp).await.is_err());
    }
    let right = (username, password);
    let device = Device::open(&server, &right, false).await.unwrap();
    device.close().await;
}

#[tokio::test]
async fn one_person_does_not_take_all_the_ports() {
    let server = server(42250, |_| {}).await;
    let ((alice, _a), (bob, _b)) = (server.member().await, server.member().await);
    let hers = credentials(&server, &alice).await;
    let mut devices = Vec::new();
    while let Ok(device) = Device::open(&server, &hers, false).await {
        devices.push(device);
        assert!(devices.len() < 50);
    }
    assert_eq!(devices.len(), 24);
    let his = credentials(&server, &bob).await;
    Device::open(&server, &his, false).await.unwrap();

    devices.pop().unwrap().close().await;
    has_relays(&server, 24).await;
    Device::open(&server, &hers, false).await.unwrap();
}

#[tokio::test]
async fn stops_past_what_a_day_allows() {
    let limit: Bytes = "2 MB".parse().unwrap();
    let server = server(42300, |config| config.turn.bytes_per_person = limit).await;
    let (alice, _client) = server.member().await;
    let credentials = credentials(&server, &alice).await;
    let device = Device::open(&server, &credentials, true).await.unwrap();
    let bob = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let to = bob.local_addr().unwrap();
    let mut came = 0;
    for _ in 0..3000 {
        device.relay.send_to(&[7; 1000], to).await.unwrap();
        match received(&bob).await {
            Some((packet, _)) => came += packet.len(),
            None => break,
        }
    }
    assert!((1_900_000..3_000_000).contains(&came), "{came}");
    assert_eq!(ask(&server, &alice, URL).await.status(), 429);
    assert!(Device::open(&server, &credentials, false).await.is_err());
}

#[tokio::test]
async fn stops_with_the_server() {
    let server = server(42350, |_| {}).await;
    let (alice, _client) = server.member().await;
    let credentials = credentials(&server, &alice).await;
    let device = Device::open(&server, &credentials, true).await.unwrap();
    let (turn, relay) = (server.turn.as_ref().unwrap().local, device.address());
    server.stop().await;
    for _ in 0..100 {
        let is_free = UdpSocket::bind(turn).await.is_ok()
            && UdpSocket::bind(("0.0.0.0", relay.port())).await.is_ok()
            && TcpStream::connect(turn).await.is_err();
        if is_free {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("a socket is still open");
}
