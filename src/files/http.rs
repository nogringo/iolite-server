use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Instant;

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use futures_util::StreamExt;
use nostr::types::Timestamp;
use nostr_push_server::http::client_addr;
use nostr_push_server::limits::network_of;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio_util::io::ReaderStream;

use super::store::{Holders, Upload};
use super::token::{Action, Token};
use super::{FileServer, content};

const FILE_TYPE: &str = "application/octet-stream";

/// A body this small is read to its end before it is refused: closing the connection in the middle
/// would hide the reason from the client.
const READ_ANYWAY: u64 = 1024 * 1024;

const REASON: HeaderName = HeaderName::from_static("x-reason");
const SHA_256: HeaderName = HeaderName::from_static("x-sha-256");

struct Refusal {
    status: StatusCode,
    reason: &'static str,
}

const fn refuse(status: StatusCode, reason: &'static str) -> Refusal {
    Refusal { status, reason }
}

/// The same for a file that is not here and for one that is not for who asks.
const NOT_FOUND: Refusal = refuse(StatusCode::NOT_FOUND, "no such file");

impl From<anyhow::Error> for Refusal {
    fn from(error: anyhow::Error) -> Self {
        tracing::error!("the file server failed: {error:#}");
        refuse(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
    }
}

impl From<std::io::Error> for Refusal {
    fn from(error: std::io::Error) -> Self {
        let is_full = error.kind() == std::io::ErrorKind::StorageFull;
        let refusal = anyhow::Error::from(error).into();
        if is_full { FULL } else { refusal }
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let reason = [(REASON, self.reason)];
        let mut response = (self.status, reason, self.reason).into_response();
        if matches!(
            self.status,
            StatusCode::TOO_MANY_REQUESTS | StatusCode::INSUFFICIENT_STORAGE
        ) {
            let hour = HeaderValue::from_static("3600");
            response.headers_mut().insert(header::RETRY_AFTER, hour);
        }
        response
    }
}

type Files = State<Arc<FileServer>>;

const UPLOAD_METHODS: &str = "HEAD, PUT, OPTIONS";
const FILE_METHODS: &str = "GET, HEAD, DELETE, OPTIONS";

pub fn router(files: Arc<FileServer>) -> Router {
    let uploads = put(upload)
        .head(check)
        .options(|| async { preflight(UPLOAD_METHODS) });
    let one = get(download)
        .delete(delete)
        .options(|| async { preflight(FILE_METHODS) });
    Router::new()
        .route("/upload", uploads)
        .route("/{name}", one)
        .layer(axum::middleware::map_response(allow_web_apps))
        .with_state(files)
}

/// BUD-01: clients look at `Allow` to know what the server does.
fn preflight(methods: &'static str) -> Response {
    let headers = [
        (header::ALLOW, methods),
        (header::ACCESS_CONTROL_ALLOW_METHODS, methods),
        (header::ACCESS_CONTROL_ALLOW_HEADERS, "Authorization, *"),
        (header::ACCESS_CONTROL_MAX_AGE, "86400"),
    ];
    (StatusCode::NO_CONTENT, headers).into_response()
}

async fn allow_web_apps(mut response: Response) -> Response {
    let headers = response.headers_mut();
    let all = HeaderValue::from_static("*");
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, all);
    let exposed = HeaderValue::from_static("X-Reason, Content-Range, Content-Length, Retry-After");
    headers.insert(header::ACCESS_CONTROL_EXPOSE_HEADERS, exposed);
    response
}

/// With or without an extension, which says nothing here.
fn hash_of(name: &str) -> Option<String> {
    let hash = name.split('.').next().unwrap_or_default();
    let is_hash = hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit());
    is_hash.then(|| hash.to_ascii_lowercase())
}

/// What a client says of a file it sends, or is about to.
struct Announced {
    token: Token,
    size: u64,
    hash: Option<String>,
    network: IpAddr,
}

impl FileServer {
    fn token(&self, headers: &HeaderMap, action: Action) -> Result<Option<Token>, Refusal> {
        Token::read(headers, action, &self.domain, Timestamp::now())
            .transpose()
            .map_err(|reason| refuse(StatusCode::UNAUTHORIZED, reason))
    }

    fn needed_token(&self, headers: &HeaderMap, action: Action) -> Result<Token, Refusal> {
        let missing = refuse(StatusCode::UNAUTHORIZED, "an authorization is needed");
        self.token(headers, action)?.ok_or(missing)
    }

    async fn announced(
        &self,
        headers: &HeaderMap,
        peer: IpAddr,
        length: HeaderName,
        kind: HeaderName,
    ) -> Result<Announced, Refusal> {
        let text = |name: &HeaderName| headers.get(name).and_then(|v| v.to_str().ok());
        let token = self.needed_token(headers, Action::Upload)?;
        if self.blocks.has_pubkey(&token.signer)
            || token.readers.iter().any(|r| self.blocks.has_pubkey(r))
        {
            return Err(refuse(StatusCode::FORBIDDEN, "not welcome here"));
        }
        let hash = match text(&SHA_256) {
            Some(hash) => match hash_of(hash) {
                Some(hash) if token.is_for(&hash) => Some(hash),
                Some(_) => return Err(OTHER_FILE),
                None => return Err(refuse(StatusCode::BAD_REQUEST, "X-SHA-256 is not a hash")),
            },
            None => None,
        };
        let size = text(&length).and_then(|size| size.parse::<u64>().ok());
        let size = size.ok_or(refuse(
            StatusCode::LENGTH_REQUIRED,
            "the length of the file is needed",
        ))?;
        if size == 0 {
            return Err(refuse(StatusCode::BAD_REQUEST, "the file is empty"));
        }
        if size > self.max_file {
            return Err(refuse(
                StatusCode::PAYLOAD_TOO_LARGE,
                "the file is too large",
            ));
        }
        let kind = text(&kind).unwrap_or(FILE_TYPE);
        if !kind
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .eq_ignore_ascii_case(FILE_TYPE)
        {
            return Err(NOT_ENCRYPTED);
        }
        let client = client_addr(headers, peer, self.trust_proxy_headers);
        let network = network_of(client);
        if !self.sent.has_room(&network, size, Instant::now()) {
            return Err(TOO_MUCH);
        }
        if !self.store.has_room(size) {
            return Err(FULL);
        }
        Ok(Announced {
            token,
            size,
            hash,
            network,
        })
    }

    /// The hash of what came, once it is all in the place of `upload`.
    async fn receive(&self, body: Body, size: u64, upload: &Upload) -> Result<String, Refusal> {
        const CUT: Refusal = refuse(StatusCode::BAD_REQUEST, "the file did not come whole");
        let mut file = tokio::fs::File::create_new(&upload.path).await?;
        let (mut hash, mut head, mut came) = (Sha256::new(), Vec::new(), 0);
        let mut body = body.into_data_stream();
        loop {
            let next = tokio::time::timeout(self.timings.silence, body.next());
            let next = next
                .await
                .map_err(|_| refuse(StatusCode::REQUEST_TIMEOUT, "nothing came for too long"))?;
            let Some(chunk) = next else { break };
            let chunk = chunk.map_err(|_| CUT)?;
            came += chunk.len() as u64;
            if came > size {
                return Err(CUT);
            }
            if head.len() < content::HEAD {
                let missing = content::HEAD - head.len();
                head.extend_from_slice(&chunk[..chunk.len().min(missing)]);
                if head.len() == content::HEAD && content::is_readable(&head) {
                    return Err(NOT_ENCRYPTED);
                }
            }
            hash.update(&chunk);
            file.write_all(&chunk).await?;
        }
        if came != size {
            return Err(CUT);
        }
        if content::is_readable(&head) {
            return Err(NOT_ENCRYPTED);
        }
        file.sync_all().await?;
        let hash = hash.finalize();
        Ok(hash.iter().map(|byte| format!("{byte:02x}")).collect())
    }

    async fn store_upload(&self, announced: Announced, body: Body) -> Result<Response, Refusal> {
        let size = announced.size;
        let Some(upload) = self.store.begin(size)? else {
            return Err(FULL);
        };
        let received = tokio::time::timeout(
            self.timings.upload,
            self.receive(body, announced.size, &upload),
        );
        let hash = received
            .await
            .map_err(|_| refuse(StatusCode::REQUEST_TIMEOUT, "the file took too long"))??;
        if announced.hash.is_some_and(|announced| announced != hash) {
            return Err(refuse(
                StatusCode::BAD_REQUEST,
                "the file is not the one of X-SHA-256",
            ));
        }
        let token = announced.token;
        if !token.is_for(&hash) {
            return Err(OTHER_FILE);
        }
        let holders = match token.readers.is_empty() {
            true => Holders::Link(token.signer),
            false => Holders::Readers(token.readers),
        };
        let now = Timestamp::now();
        self.store.keep(upload, &hash, &holders, now).await?;
        self.metrics.files_taken.add();
        let descriptor = json!({
            "url": format!("{}/{hash}.bin", self.url),
            "sha256": hash,
            "size": size,
            "type": FILE_TYPE,
            "uploaded": now.as_secs(),
        });
        // The same when the file was here: who sends it must not learn it.
        Ok((StatusCode::CREATED, axum::Json(descriptor)).into_response())
    }
}

const NOT_ENCRYPTED: Refusal = refuse(
    StatusCode::UNSUPPORTED_MEDIA_TYPE,
    "this server only takes encrypted files, as application/octet-stream",
);
const OTHER_FILE: Refusal = refuse(
    StatusCode::FORBIDDEN,
    "the authorization is for another file",
);
const TOO_MUCH: Refusal = refuse(
    StatusCode::TOO_MANY_REQUESTS,
    "too much from this address today, try again later",
);
const FULL: Refusal = refuse(
    StatusCode::INSUFFICIENT_STORAGE,
    "this server is full, try again later",
);

/// BUD-06: what an upload would be answered, without the file.
async fn check(
    State(files): Files,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<StatusCode, Refusal> {
    let length = HeaderName::from_static("x-content-length");
    let kind = HeaderName::from_static("x-content-type");
    files.announced(&headers, peer.ip(), length, kind).await?;
    Ok(StatusCode::OK)
}

/// BUD-02.
async fn upload(
    State(files): Files,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Result<Response, Refusal> {
    let (parts, body) = request.into_parts();
    let headers = &parts.headers;
    let (length, kind) = (header::CONTENT_LENGTH, header::CONTENT_TYPE);
    let announced = files.announced(headers, peer.ip(), length, kind).await;
    let announced = match announced {
        Ok(announced) => announced,
        Err(refusal) => {
            files.metrics.files_refused.add();
            read_to_its_end(headers, body, &files).await;
            return Err(refusal);
        }
    };
    let (network, size) = (announced.network, announced.size);
    if !files.sent.take(network, size, Instant::now()) {
        return Err(TOO_MUCH);
    }
    let result = files.store_upload(announced, body).await;
    if result.is_err() {
        files.sent.give_back(&network, size);
        files.metrics.files_refused.add();
    }
    result
}

async fn read_to_its_end(headers: &HeaderMap, body: Body, files: &FileServer) {
    let length = headers.get(header::CONTENT_LENGTH);
    let length = length.and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
    if length.is_some_and(|length| length <= READ_ANYWAY) {
        let mut body = body.into_data_stream();
        let read = async { while let Some(Ok(_)) = body.next().await {} };
        let _ = tokio::time::timeout(files.timings.silence, read).await;
    }
}

/// BUD-01. The kinds of files that a browser could run are never served as such.
async fn download(
    State(files): Files,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Result<Response, Refusal> {
    let hash = hash_of(&name).ok_or(NOT_FOUND)?;
    let token = files.token(&headers, Action::Get)?;
    let reader = token.filter(|token| token.is_for(&hash));
    let reader = reader.map(|token| token.signer);
    let found = files
        .store
        .find(&hash, reader.as_ref(), Timestamp::now())
        .await?;
    let (path, size) = found.ok_or(NOT_FOUND)?;

    let etag = format!("\"{hash}\"");
    let text = |name: HeaderName| headers.get(name).and_then(|v| v.to_str().ok());
    let range = text(header::RANGE).filter(|_| text(header::IF_RANGE).is_none_or(|v| v == etag));
    let range = range.map_or(Range::All, |range| Range::parse(range, size));
    let (start, end, status) = match range {
        Range::All => (0, size, StatusCode::OK),
        Range::Part(start, end) => (start, end, StatusCode::PARTIAL_CONTENT),
        Range::Outside => {
            let range = [(header::CONTENT_RANGE, format!("bytes */{size}"))];
            return Ok((StatusCode::RANGE_NOT_SATISFIABLE, range).into_response());
        }
    };
    let mut file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        // It went in the meantime.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(NOT_FOUND),
        Err(e) => return Err(e.into()),
    };
    file.seek(std::io::SeekFrom::Start(start)).await?;

    let mut response = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, FILE_TYPE)
        .header(header::CONTENT_LENGTH, end - start)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::ETAG, etag)
        // It goes when its people delete it: no copy may stay on the way.
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONTENT_DISPOSITION, "attachment")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; sandbox",
        );
    if status == StatusCode::PARTIAL_CONTENT {
        let range = format!("bytes {start}-{}/{size}", end - 1);
        response = response.header(header::CONTENT_RANGE, range);
    }
    let body = Body::from_stream(ReaderStream::new(file.take(end - start)));
    Ok(response.body(body).expect("the headers are valid"))
}

/// BUD-12.
async fn delete(
    State(files): Files,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, Refusal> {
    let hash = hash_of(&name).ok_or(NOT_FOUND)?;
    let token = files.needed_token(&headers, Action::Delete)?;
    if !token.is_for(&hash) {
        return Err(OTHER_FILE);
    }
    match files.store.release(&hash, &token.signer).await? {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err(NOT_FOUND),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Range {
    All,
    /// The end is not part of it.
    Part(u64, u64),
    Outside,
}

impl Range {
    /// Several ranges at once are answered with the whole file, as HTTP allows.
    fn parse(text: &str, size: u64) -> Self {
        let range = text.strip_prefix("bytes=").and_then(|r| r.split_once('-'));
        let Some((first, last)) = range else {
            return Self::All;
        };
        let number = |text: &str| text.trim().parse::<u64>();
        match (first.trim().is_empty(), last.trim().is_empty()) {
            (false, true) => match number(first) {
                Ok(first) if first < size => Self::Part(first, size),
                Ok(_) => Self::Outside,
                Err(_) => Self::All,
            },
            (true, false) => match number(last) {
                Ok(0) => Self::Outside,
                Ok(last) => Self::Part(size.saturating_sub(last), size),
                Err(_) => Self::All,
            },
            (false, false) => match (number(first), number(last)) {
                (Ok(first), Ok(last)) if first > last => Self::All,
                (Ok(first), Ok(_)) if first >= size => Self::Outside,
                (Ok(first), Ok(last)) => Self::Part(first, last.saturating_add(1).min(size)),
                _ => Self::All,
            },
            (true, true) => Self::All,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_range() {
        for (text, range) in [
            ("bytes=0-99", Range::Part(0, 100)),
            ("bytes=900-", Range::Part(900, 1000)),
            ("bytes=900-5000", Range::Part(900, 1000)),
            ("bytes=-100", Range::Part(900, 1000)),
            ("bytes=-5000", Range::Part(0, 1000)),
            ("bytes=1000-", Range::Outside),
            ("bytes=-0", Range::Outside),
            ("bytes=5-1", Range::All),
            ("bytes=0-1,5-6", Range::All),
            ("bytes=-", Range::All),
            ("pages=1-2", Range::All),
        ] {
            assert_eq!(Range::parse(text, 1000), range, "{text}");
        }
    }
}
