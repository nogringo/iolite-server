mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use common::*;
use iolite_server::config::Bytes;
use nostr::prelude::*;
use reqwest::{Method, RequestBuilder, Response};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// What an encrypted file looks like.
fn noise(size: usize) -> Vec<u8> {
    let mut noise = Vec::new();
    while noise.len() < size {
        noise.extend(Keys::generate().public_key().to_bytes());
    }
    noise.truncate(size);
    noise
}

fn hash_of(file: &[u8]) -> String {
    let hash = Sha256::digest(file);
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn token(keys: &Keys, action: &str, tags: &[[&str; 2]]) -> String {
    let expiration = (now() + 60).to_string();
    let all = [["t", action], ["expiration", &expiration]];
    let tags = all.iter().chain(tags).map(|tag| Tag::parse(*tag).unwrap());
    let event = sign_content(keys, Kind::BlossomAuth, now(), tags, "a file");
    format!("Nostr {}", URL_SAFE_NO_PAD.encode(event.as_json()))
}

fn request(server: &TestServer, method: Method, path: &str) -> RequestBuilder {
    reqwest::Client::new().request(method, server.http(path))
}

async fn upload(server: &TestServer, keys: &Keys, file: &[u8], readers: &[&Keys]) -> Response {
    let hash = hash_of(file);
    let readers: Vec<_> = readers.iter().map(|k| k.public_key().to_hex()).collect();
    let mut tags = vec![["x", hash.as_str()]];
    tags.extend(readers.iter().map(|reader| ["p", reader.as_str()]));
    let request = request(server, Method::PUT, "/upload")
        .header("authorization", token(keys, "upload", &tags))
        .header("content-type", "application/octet-stream")
        .body(file.to_vec());
    request.send().await.unwrap()
}

async fn get(server: &TestServer, hash: &str, reader: Option<&Keys>) -> Response {
    let mut request = request(server, Method::GET, &format!("/{hash}"));
    if let Some(keys) = reader {
        request = request.header("authorization", token(keys, "get", &[]));
    }
    request.send().await.unwrap()
}

async fn delete(server: &TestServer, hash: &str, keys: &Keys) -> u16 {
    let token = token(keys, "delete", &[["x", hash]]);
    let request = request(server, Method::DELETE, &format!("/{hash}"));
    let answer = request.header("authorization", token).send().await;
    answer.unwrap().status().as_u16()
}

fn files_in(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        match path.is_dir() {
            true => found.extend(files_in(&path)),
            false => found.push(path),
        }
    }
    found
}

fn reason(answer: &Response) -> &str {
    answer.headers()["x-reason"].to_str().unwrap()
}

#[tokio::test]
async fn a_file_by_link_is_open_to_all() {
    let server = TestServer::start().await;
    let (keys, file) = (Keys::generate(), noise(100_000));
    let hash = hash_of(&file);

    let answer = upload(&server, &keys, &file, &[]).await;
    assert_eq!(answer.status(), 201);
    assert_eq!(answer.headers()["access-control-allow-origin"], "*");
    let descriptor: Value = answer.json().await.unwrap();
    let url = format!("https://iolite.example.com/{hash}.bin");
    assert_eq!(descriptor["url"], url);
    assert_eq!(descriptor["sha256"], hash);
    assert_eq!(descriptor["size"], 100_000);
    assert_eq!(descriptor["type"], "application/octet-stream");

    for name in [hash.clone(), format!("{hash}.bin"), format!("{hash}.html")] {
        let answer = get(&server, &name, None).await;
        assert_eq!(answer.status(), 200);
        for (name, value) in [
            ("content-type", "application/octet-stream"),
            ("content-disposition", "attachment"),
            ("content-security-policy", "default-src 'none'; sandbox"),
            ("x-content-type-options", "nosniff"),
            ("cache-control", "no-store"),
            ("access-control-allow-origin", "*"),
        ] {
            assert_eq!(answer.headers()[name], value);
        }
        assert_eq!(answer.bytes().await.unwrap(), file);
    }
    let head = request(&server, Method::HEAD, &format!("/{hash}"));
    let head = head.send().await.unwrap();
    assert_eq!(head.status(), 200);
    assert_eq!(head.headers()["content-length"], "100000");
    assert_eq!(head.headers()["accept-ranges"], "bytes");

    // sent again by someone else, who must not learn that it was here
    let other = Keys::generate();
    let again = upload(&server, &other, &file, &[]).await;
    assert_eq!(again.status(), 201);
    assert_eq!(server.files.as_ref().unwrap().stored().count, 1);
    assert_eq!(delete(&server, &hash, &keys).await, 204);
    assert_eq!(delete(&server, &hash, &keys).await, 404);
    assert_eq!(get(&server, &hash, None).await.status(), 200);
    assert_eq!(delete(&server, &hash, &other).await, 204);
    assert_eq!(get(&server, &hash, None).await.status(), 404);
    assert!(files_in(&server.data.path().join("files/kept")).is_empty());
    assert_eq!(server.files.as_ref().unwrap().stored().bytes, 0);
}

#[tokio::test]
async fn a_player_reads_a_part_of_a_file() {
    let server = TestServer::start().await;
    let file = noise(1000);
    let hash = hash_of(&file);
    upload(&server, &Keys::generate(), &file, &[]).await;
    let part = async |name: &str, value: &str, etag: &str| {
        let request = request(&server, Method::GET, &format!("/{hash}"));
        let request = request.header(name, value).header("if-range", etag);
        request.send().await.unwrap()
    };

    let etag = format!("\"{hash}\"");
    let answer = part("range", "bytes=100-199", &etag).await;
    assert_eq!(answer.status(), 206);
    assert_eq!(answer.headers()["content-range"], "bytes 100-199/1000");
    assert_eq!(answer.headers()["content-length"], "100");
    assert_eq!(answer.bytes().await.unwrap(), file[100..200]);

    let answer = part("range", "bytes=-1", &etag).await;
    assert_eq!(answer.bytes().await.unwrap(), file[999..]);
    let answer = part("range", "bytes=5000-", &etag).await;
    assert_eq!(answer.status(), 416);
    assert_eq!(answer.headers()["content-range"], "bytes */1000");
    let answer = part("range", "bytes=100-199", "\"another\"").await;
    assert_eq!(answer.status(), 200);
}

#[tokio::test]
async fn a_file_for_its_recipients_looks_missing_to_others() {
    let server = TestServer::start().await;
    let [sender, alice, bob, other] = std::array::from_fn(|_| Keys::generate());
    let file = noise(5000);
    let hash = hash_of(&file);
    let answer = upload(&server, &sender, &file, &[&alice, &bob]).await;
    assert_eq!(answer.status(), 201);

    for reader in [&alice, &bob] {
        let answer = get(&server, &hash, Some(reader)).await;
        assert_eq!(answer.status(), 200);
        assert_eq!(answer.bytes().await.unwrap(), file);
    }
    let nothing = hash_of(b"nothing");
    let missing = get(&server, &nothing, None).await;
    let headers = |answer: &Response| {
        let mut headers = answer.headers().clone();
        headers.remove("date");
        headers
    };
    let missing_headers = headers(&missing);
    for reader in [None, Some(&sender), Some(&other)] {
        let answer = get(&server, &hash, reader).await;
        assert_eq!(answer.status(), missing.status());
        assert_eq!(headers(&answer), missing_headers);
    }
    assert_eq!(delete(&server, &hash, &sender).await, 404);
    assert_eq!(delete(&server, &hash, &other).await, 404);

    // a token for another file, or for this one by its name
    let path = format!("/{hash}");
    for (named, status) in [(&nothing, 404), (&hash, 200)] {
        let token = token(&alice, "get", &[["x", named]]);
        let request = request(&server, Method::GET, &path).header("authorization", token);
        assert_eq!(request.send().await.unwrap().status(), status);
    }
    let wrong = request(&server, Method::GET, &path).header("authorization", "Nostr nothing");
    assert_eq!(wrong.send().await.unwrap().status(), 401);

    assert_eq!(delete(&server, &hash, &alice).await, 204);
    assert_eq!(get(&server, &hash, Some(&alice)).await.status(), 404);
    assert_eq!(get(&server, &hash, Some(&bob)).await.status(), 200);
    assert_eq!(delete(&server, &hash, &bob).await, 204);
    assert!(files_in(&server.data.path().join("files/kept")).is_empty());
}

#[tokio::test]
async fn refuses_what_is_not_an_encrypted_file() {
    let server = TestServer::start_with(|config| config.files.max_file = Bytes(50_000)).await;
    let keys = Keys::generate();
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend(noise(5000));
    let page = b"<!doctype html><script>alert(1)</script>".to_vec();
    let tag = 16;
    for (file, status) in [
        (png, 415),
        (page, 415),
        (noise(50_000 + tag), 201),
        (noise(50_000 + tag + 1), 413),
    ] {
        let answer = upload(&server, &keys, &file, &[]).await;
        assert_eq!(answer.status(), status, "{}", file.len());
    }

    let file = noise(100);
    let (hash, other) = (hash_of(&file), hash_of(b"other"));
    let good = token(&keys, "upload", &[["x", &hash]]);
    let send = async |change: fn(RequestBuilder) -> RequestBuilder, token: Option<&str>| {
        let mut request = request(&server, Method::PUT, "/upload").body(file.clone());
        if let Some(token) = token {
            request = request.header("authorization", token);
        }
        change(request).send().await.unwrap()
    };
    let same = |request: RequestBuilder| request;
    assert_eq!(send(same, None).await.status(), 401);
    for (action, hash, status) in [("get", &hash, 401), ("upload", &other, 403)] {
        let wrong = token(&keys, action, &[["x", hash]]);
        assert_eq!(send(same, Some(&wrong)).await.status(), status);
    }
    let image = |request: RequestBuilder| request.header("content-type", "image/png");
    let answer = send(image, Some(&good)).await;
    assert_eq!(answer.status(), 415);
    assert!(reason(&answer).contains("encrypted"));
    let of_unknown_length = request(&server, Method::PUT, "/upload")
        .header("authorization", &good)
        .header("transfer-encoding", "chunked")
        .body(reqwest::Body::wrap_stream(futures_util::stream::iter([
            Ok::<_, std::io::Error>(file.clone()),
        ])));
    assert_eq!(of_unknown_length.send().await.unwrap().status(), 411);

    assert!(files_in(&server.data.path().join("files/coming")).is_empty());
    assert_eq!(server.files.as_ref().unwrap().stored().count, 1);
    // some clients write it in plain base64
    let plain = URL_SAFE_NO_PAD.decode(good.strip_prefix("Nostr ").unwrap());
    let plain = format!("Nostr {}", STANDARD.encode(plain.unwrap()));
    assert_eq!(send(same, Some(&plain)).await.status(), 201);
}

#[tokio::test]
async fn says_before_the_upload_what_it_would_answer() {
    let server = TestServer::start().await;
    let keys = Keys::generate();
    let hash = hash_of(b"a file");
    let check = async |size: &str, kind: &str, named: &str| {
        let request = request(&server, Method::HEAD, "/upload")
            .header("authorization", token(&keys, "upload", &[["x", &hash]]))
            .header("x-sha-256", named)
            .header("x-content-type", kind)
            .header("x-content-length", size);
        request.send().await.unwrap().status().as_u16()
    };
    let kind = "application/octet-stream";
    assert_eq!(check("1000", kind, &hash).await, 200);
    assert_eq!(check("1000", "image/png", &hash).await, 415);
    // 100 MB, and the tag of the encryption
    assert_eq!(check("100000016", kind, &hash).await, 200);
    assert_eq!(check("100000017", kind, &hash).await, 413);
    assert_eq!(check("0", kind, &hash).await, 400);
    assert_eq!(check("1000", kind, &hash_of(b"other")).await, 403);
    assert_eq!(check("1000", kind, "ab").await, 400);

    for (path, methods) in [
        ("/upload".into(), "HEAD, PUT, OPTIONS"),
        (format!("/{hash}"), "GET, HEAD, DELETE, OPTIONS"),
    ] {
        let answer = request(&server, Method::OPTIONS, &path).send().await;
        let answer = answer.unwrap();
        assert_eq!(answer.status(), 204);
        assert_eq!(answer.headers()["access-control-allow-origin"], "*");
        assert_eq!(answer.headers()["access-control-allow-methods"], methods);
        assert_eq!(answer.headers()["allow"], methods);
    }
    for path in ["/mirror", "/media", "/list/ab", "/favicon.ico"] {
        assert_eq!(get(&server, &path[1..], None).await.status(), 404);
    }
}

#[tokio::test]
async fn asks_to_come_back_later_when_there_is_too_much() {
    let server = TestServer::start_with(|config| {
        config.files.max_file = Bytes(10_000);
        config.files.bytes_per_address = Bytes(25_000);
    })
    .await;
    let keys = Keys::generate();
    for _ in 0..2 {
        let answer = upload(&server, &keys, &noise(10_000), &[]).await;
        assert_eq!(answer.status(), 201);
    }
    let mut png = b"\x89PNG".to_vec();
    png.extend(noise(4000));
    let refused = upload(&server, &keys, &png, &[]).await;
    assert_eq!(refused.status(), 415, "and it does not count");
    let answer = upload(&server, &keys, &noise(10_000), &[]).await;
    assert_eq!(answer.status(), 429);
    assert!(answer.headers().contains_key("retry-after"));
    let answer = upload(&server, &keys, &noise(5000), &[]).await;
    assert_eq!(answer.status(), 201);

    let server = TestServer::start_with(|config| {
        config.files.max_file = Bytes(10_000);
        config.files.max_storage = Bytes(25_000);
    })
    .await;
    let files: Vec<_> = (0..3).map(|_| noise(10_000)).collect();
    for (file, status) in files.iter().zip([201, 201, 507]) {
        let answer = upload(&server, &keys, file, &[]).await;
        assert_eq!(answer.status(), status);
    }
    assert_eq!(delete(&server, &hash_of(&files[0]), &keys).await, 204);
    let answer = upload(&server, &keys, &files[2], &[]).await;
    assert_eq!(answer.status(), 201);
}

#[tokio::test]
async fn a_file_goes_after_its_time_even_if_it_is_read_every_day() {
    let server = TestServer::start().await;
    let (keys, file) = (Keys::generate(), noise(1000));
    let hash = hash_of(&file);
    upload(&server, &keys, &file, &[]).await;
    let files = server.files.clone().unwrap();
    let day = |count: u64| Timestamp::from_secs(now() + count * DAY);
    for count in 0..28 {
        assert_eq!(files.purge(day(count)).await.unwrap(), 0);
        assert_eq!(get(&server, &hash, None).await.status(), 200);
    }
    assert_eq!(files.purge(day(28)).await.unwrap(), 1);
    assert_eq!(get(&server, &hash, None).await.status(), 404);
    assert!(files_in(&server.data.path().join("files/kept")).is_empty());
}

#[tokio::test]
async fn keeps_its_files_over_a_restart() {
    let server = TestServer::start().await;
    let (keys, file) = (Keys::generate(), noise(1000));
    let hash = hash_of(&file);
    upload(&server, &keys, &file, &[]).await;
    let data = server.stop().await;

    // what a server that stopped in the middle leaves
    let dir = data.path().join("files");
    let lost = hash_of(b"lost");
    std::fs::create_dir_all(dir.join("kept").join(&lost[..2])).unwrap();
    std::fs::write(dir.join("kept").join(&lost[..2]).join(&lost), "lost").unwrap();
    std::fs::write(dir.join("coming/half"), "half").unwrap();

    let server = TestServer::start_in(data, |_| {}).await;
    assert_eq!(get(&server, &hash, None).await.bytes().await.unwrap(), file);
    assert_eq!(files_in(&dir.join("kept")).len(), 1);
    assert!(files_in(&dir.join("coming")).is_empty());
    let stored = server.files.as_ref().unwrap().stored();
    assert_eq!((stored.count, stored.bytes), (1, 1000));
}

#[tokio::test]
async fn gives_up_on_an_upload_that_stops() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let server = TestServer::start().await;
    let (keys, file) = (Keys::generate(), noise(1000));
    let token = token(&keys, "upload", &[["x", &hash_of(&file)]]);
    let mut socket = tokio::net::TcpStream::connect(server.addr).await.unwrap();
    let head = format!(
        "PUT /upload HTTP/1.1\r\nhost: localhost\r\ncontent-length: 1000\r\nauthorization: {token}\r\n\r\n"
    );
    socket.write_all(head.as_bytes()).await.unwrap();
    socket.write_all(&file[..500]).await.unwrap();
    let mut answer = vec![0; 1000];
    let read = tokio::time::timeout(Duration::from_secs(5), socket.read(&mut answer));
    let read = read.await.expect("no answer").unwrap();
    let answer = String::from_utf8_lossy(&answer[..read]).into_owned();
    assert!(answer.starts_with("HTTP/1.1 408"), "{answer}");
    assert!(files_in(&server.data.path().join("files/coming")).is_empty());
}
