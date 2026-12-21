mod common;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::*;
use nostr::prelude::*;
use reqwest::{Method, Response};
use serde_json::{Value, json};

const LOGIN: &str = "https://iolite.example.com/admin/api/login";

struct Page<'a> {
    server: &'a TestServer,
    cookie: String,
}

async fn log_in(server: &TestServer, keys: &Keys, url: &str) -> Response {
    let tags = [["u", url], ["method", "POST"]].map(|tag| Tag::parse(tag).unwrap());
    let event = sign(keys, Kind::HttpAuth, now(), tags);
    let token = format!("Nostr {}", STANDARD.encode(event.as_json()));
    let request = reqwest::Client::new().post(server.http("/admin/api/login"));
    let request = request.header("authorization", token);
    request.send().await.unwrap()
}

impl<'a> Page<'a> {
    async fn open(server: &'a TestServer, keys: &Keys) -> Self {
        let answer = log_in(server, keys, LOGIN).await;
        assert_eq!(answer.status(), 204);
        let cookie = answer.headers()["set-cookie"].to_str().unwrap();
        for attribute in ["HttpOnly", "SameSite=Strict", "Secure", "Path=/admin"] {
            assert!(cookie.contains(attribute), "{cookie}");
        }
        let cookie = cookie.split(';').next().unwrap().into();
        Self { server, cookie }
    }

    async fn call(&self, method: Method, path: &str, body: Value) -> (u16, Value) {
        let url = self.server.http(&format!("/admin/api/{path}"));
        let request = reqwest::Client::new().request(method, url);
        let request = request
            .header("cookie", &self.cookie)
            .header("x-requested-with", "admin")
            .json(&body);
        let answer = request.send().await.unwrap();
        let status = answer.status().as_u16();
        (status, answer.json().await.unwrap_or_default())
    }

    async fn overview(&self) -> Value {
        let (status, overview) = self.call(Method::GET, "overview", json!({})).await;
        assert_eq!(status, 200, "{overview}");
        overview
    }
}

async fn start() -> (TestServer, Keys) {
    let keys = Keys::generate();
    let admin = keys.public_key().to_bech32().unwrap();
    let server = TestServer::start_with(|config| config.admins = vec![admin]).await;
    (server, keys)
}

#[tokio::test]
async fn opens_for_the_admins_alone() {
    let (server, admin) = start().await;
    let page = reqwest::get(server.http("/admin")).await.unwrap();
    assert_eq!(page.status(), 200);
    assert_eq!(page.headers()["x-frame-options"], "DENY");
    let policy = page.headers()["content-security-policy"].to_str().unwrap();
    assert!(policy.starts_with("default-src 'none'; script-src 'self'"));

    let overview = server.http("/admin/api/overview");
    assert_eq!(reqwest::get(&overview).await.unwrap().status(), 401);
    let stranger = log_in(&server, &Keys::generate(), LOGIN).await;
    assert_eq!(stranger.status(), 403);
    let elsewhere = "https://other.example.com/admin/api/login";
    let replayed = log_in(&server, &admin, elsewhere).await;
    assert_eq!(replayed.status(), 401);

    let page = Page::open(&server, &admin).await;
    page.overview().await;
    // another site can make the browser send the cookie at most, not this header
    let forged = reqwest::Client::new()
        .post(server.http("/admin/api/logout"))
        .header("cookie", &page.cookie);
    assert_eq!(forged.send().await.unwrap().status(), 403);
    let (status, _) = page.call(Method::POST, "logout", json!({})).await;
    assert_eq!(status, 204);
    let (status, _) = page.call(Method::GET, "overview", json!({})).await;
    assert_eq!(status, 401);

    let server = TestServer::start().await;
    let page = reqwest::get(server.http("/admin")).await.unwrap();
    assert_eq!(page.status(), 404, "there is none without an admin");
}

#[tokio::test]
async fn shows_what_the_server_holds() {
    let (server, admin) = start().await;
    let (alice, mut client) = server.member().await;
    client.accepts(&wrap_for(alice.public_key())).await;
    let page = Page::open(&server, &admin).await;
    let overview = page.overview().await;
    assert_eq!(overview["problems"], json!([]));
    assert_eq!(overview["relay"]["inboxes"], 1);
    assert_eq!(overview["relay"]["messages"]["count"], 1);
    assert_eq!(overview["relay"]["messages"]["bytes"], 4096);
    assert_eq!(overview["relay"]["data"]["count"], 0);
    assert_eq!(overview["files"]["files"]["count"], 0);
    assert_eq!(overview["push"]["pending"], 0);
    let alice = alice.public_key();
    for name in [alice.to_hex(), alice.to_bech32().unwrap()] {
        assert!(!overview.to_string().contains(&name), "says who is here");
    }
}

#[tokio::test]
async fn acts_on_the_messages_to_send_later() {
    let (server, admin) = start().await;
    let (alice, _) = server.member().await;
    let scheduler = server.scheduler.unwrap();
    let wrap = wrap_at(alice.public_key(), now() + 60).0;
    let keys = Keys::generate();
    let request = job(&keys, &scheduler, now() + 60, &wrap, &[RELAY_URL]);
    let mut sender = Client::connect_to(&server, "/scheduler").await;
    sender.accepts(&request).await;

    let page = Page::open(&server, &admin).await;
    let jobs = async |state: &str| {
        let path = format!("jobs?state={state}");
        page.call(Method::GET, &path, json!({})).await.1["jobs"].clone()
    };
    let waiting = jobs("scheduled").await;
    assert_eq!(waiting.as_array().unwrap().len(), 1);
    assert_eq!(waiting[0]["id"], request.id.to_hex());
    assert_eq!(waiting[0]["relays"], json!([RELAY_URL]));
    assert!(!waiting.to_string().contains(&wrap.content));
    assert_eq!(page.overview().await["scheduler"]["jobs"]["scheduled"], 1);

    let path = format!("jobs/{}", request.id);
    let retry = format!("{path}/retry");
    let (status, _) = page.call(Method::POST, &retry, json!({})).await;
    assert_eq!(status, 409, "it did not fail");
    let cancel = format!("{path}/cancel");
    let (status, _) = page.call(Method::POST, &cancel, json!({})).await;
    assert_eq!(status, 204);
    assert_eq!(jobs("scheduled").await, json!([]));
    assert_eq!(jobs("cancelled").await.as_array().unwrap().len(), 1);
    let (status, _) = page.call(Method::POST, &cancel, json!({})).await;
    assert_eq!(status, 409);
}

#[tokio::test]
async fn blocks_a_pubkey_or_an_address() {
    let (server, admin) = start().await;
    let page = Page::open(&server, &admin).await;
    let (alice, mut client) = server.member().await;
    let block = async |target: &str| {
        let body = json!({ "target": target, "reason": " spam " });
        page.call(Method::POST, "blocks", body).await.0
    };
    assert_eq!(block("nobody").await, 400);
    assert_eq!(block(&admin.public_key().to_hex()).await, 400);

    let npub = alice.public_key().to_bech32().unwrap();
    assert_eq!(block(&alice.public_key().to_hex()).await, 204);
    let wrap = wrap_for(alice.public_key());
    client
        .refuses(&wrap, "blocked: the recipient has no inbox here")
        .await;
    let list = inbox_list(&alice, now(), &[RELAY_URL]);
    client.refuses(&list, "blocked: not welcome here").await;
    let blocks = page.overview().await["blocks"].clone();
    assert_eq!(blocks[0]["target"], npub);
    assert_eq!(blocks[0]["reason"], "spam");
    let body = json!({ "target": npub });
    let (status, _) = page.call(Method::POST, "blocks/remove", body).await;
    assert_eq!(status, 204);
    client.accepts(&wrap).await;

    // the admin itself stays open
    assert_eq!(block("127.0.0.0/8").await, 204);
    let wrap = wrap_for(alice.public_key());
    client.refuses(&wrap, "blocked: not welcome here").await;
    for path in ["/", "/scheduler", "/healthz", "/push/v1/info", "/nothing"] {
        let answer = reqwest::get(server.http(path)).await.unwrap();
        assert_eq!(answer.status(), 403, "{path}");
    }
    let body = json!({ "target": "127.0.0.0/8" });
    let (status, _) = page.call(Method::POST, "blocks/remove", body).await;
    assert_eq!(status, 204);
    let answer = reqwest::get(server.http("/healthz")).await.unwrap();
    assert_eq!(answer.status(), 200);
}
