use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, HeaderValue, header};
use nostr::prelude::PublicKey;
use sha2::{Digest, Sha256};

const COOKIE: &str = "iolite_admin";
const LIFETIME: Duration = Duration::from_secs(12 * 3600);

pub const NO_COOKIE: HeaderValue =
    HeaderValue::from_static("iolite_admin=; Path=/admin; HttpOnly; SameSite=Strict; Max-Age=0");

struct Session {
    pubkey: PublicKey,
    until: Instant,
}

/// In memory, under the hash of their token: a restart logs everyone out.
#[derive(Default)]
pub struct Sessions(Mutex<HashMap<[u8; 32], Session>>);

fn tokens(headers: &HeaderMap) -> impl Iterator<Item = [u8; 32]> {
    let cookies = headers.get_all(header::COOKIE).iter();
    let cookies = cookies.filter_map(|v| v.to_str().ok());
    let cookies = cookies.flat_map(|v| v.split(';').filter_map(|c| c.trim().split_once('=')));
    cookies
        .filter(|(name, _)| *name == COOKIE)
        .map(|(_, token)| Sha256::digest(token).into())
}

impl Sessions {
    /// The cookie of a new one.
    pub fn open(&self, pubkey: PublicKey, https: bool) -> anyhow::Result<HeaderValue> {
        let mut token = [0; 32];
        getrandom::fill(&mut token)?;
        let token = token.map(|byte| format!("{byte:02x}")).concat();
        let now = Instant::now();
        let until = now + LIFETIME;
        let mut sessions = self.0.lock().unwrap();
        sessions.retain(|_, session| session.until > now);
        sessions.insert(Sha256::digest(&token).into(), Session { pubkey, until });
        let secure = if https { "; Secure" } else { "" };
        let lifetime = LIFETIME.as_secs();
        Ok(HeaderValue::try_from(format!(
            "{COOKIE}={token}; Path=/admin; HttpOnly; SameSite=Strict; Max-Age={lifetime}{secure}"
        ))?)
    }

    pub fn find(&self, headers: &HeaderMap) -> Option<PublicKey> {
        let (sessions, now) = (self.0.lock().unwrap(), Instant::now());
        tokens(headers)
            .filter_map(|token| sessions.get(&token))
            .find(|session| session.until > now)
            .map(|session| session.pubkey)
    }

    pub fn close(&self, headers: &HeaderMap) {
        let mut sessions = self.0.lock().unwrap();
        for token in tokens(headers) {
            sessions.remove(&token);
        }
    }
}
