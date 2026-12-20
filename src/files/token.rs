//! The authorizations of Blossom (BUD-11): a kind 24242 that says what its signer wants.

use axum::http::{HeaderMap, header};
use base64::Engine;
use base64::alphabet::URL_SAFE;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use nostr::prelude::*;

use crate::keys::parse_pubkey;

/// How far ahead of the server the clock of a client may be.
const MAX_AHEAD: u64 = 60;

/// More people than a message that is not by link is for.
const MAX_READERS: usize = 50;

/// BUD-11 wants it without padding, others leave it.
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &URL_SAFE,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Get,
    Upload,
    Delete,
}

impl Action {
    fn name(self) -> &'static str {
        match self {
            Self::Get => "get",
            Self::Upload => "upload",
            Self::Delete => "delete",
        }
    }
}

#[derive(Debug)]
pub struct Token {
    pub signer: PublicKey,
    /// Who an uploaded file is for. Nobody in particular when it goes by link.
    pub readers: Vec<PublicKey>,
    hashes: Vec<String>,
}

impl Token {
    /// None when the request has none.
    pub fn read(
        headers: &HeaderMap,
        action: Action,
        domain: &str,
        now: Timestamp,
    ) -> Option<Result<Self, &'static str>> {
        let value = headers.get(header::AUTHORIZATION)?;
        let value = value.to_str().ok().and_then(|v| v.strip_prefix("Nostr "));
        Some(match value {
            Some(value) => Self::check(value.trim(), action, domain, now),
            None => Err("the Authorization scheme must be Nostr"),
        })
    }

    fn check(
        value: &str,
        action: Action,
        domain: &str,
        now: Timestamp,
    ) -> Result<Self, &'static str> {
        let value = value.replace('+', "-").replace('/', "_");
        let json = BASE64.decode(value);
        let json = json.map_err(|_| "the authorization is not in base64url")?;
        let event = Event::from_json(json).map_err(|_| "the authorization is not an event")?;
        if event.kind != Kind::BlossomAuth {
            return Err("the authorization must be a kind 24242");
        }
        let all = |name: &'static str| {
            let tags = event.tags.iter().filter(move |tag| tag.kind() == name);
            tags.filter_map(|tag| tag.content())
        };
        if event.created_at.as_secs() > now.as_secs() + MAX_AHEAD {
            return Err("the authorization is dated in the future");
        }
        let expiration = all("expiration").next().and_then(|at| at.parse().ok());
        let expiration: u64 = expiration.ok_or("the authorization has no expiration")?;
        if expiration <= now.as_secs() {
            return Err("the authorization expired");
        }
        if all("t").next() != Some(action.name()) {
            return Err("the authorization is for something else");
        }
        if all("server").next().is_some() && !all("server").any(|server| is_at(server, domain)) {
            return Err("the authorization is for another server");
        }
        let hashes: Vec<String> = all("x").map(str::to_ascii_lowercase).collect();
        if hashes.is_empty() && action != Action::Get {
            return Err("the authorization names no file");
        }
        let mut readers = Vec::new();
        if action == Action::Upload {
            for reader in all("p") {
                let reader = parse_pubkey(reader).ok_or("invalid p tag")?;
                if !readers.contains(&reader) {
                    readers.push(reader);
                }
            }
            if readers.len() > MAX_READERS {
                return Err("the file is for too many people");
            }
        }
        event.verify().map_err(|_| "invalid signature")?;
        Ok(Self {
            signer: event.pubkey,
            readers,
            hashes,
        })
    }

    /// Without any, a token to read is for every file.
    pub fn is_for(&self, hash: &str) -> bool {
        self.hashes.is_empty() || self.hashes.iter().any(|known| known == hash)
    }
}

/// `server` is a name, as BUD-11 wants it, or an address, as some write it.
fn is_at(server: &str, domain: &str) -> bool {
    let name = |text: &str| {
        let text = text.split_once("://").map_or(text, |(_, rest)| rest);
        let host = text.split('/').next().unwrap_or_default();
        let host = match host.rsplit_once(':') {
            Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => host,
            _ => host,
        };
        host.to_ascii_lowercase()
    };
    name(server) == name(domain)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "b1674191a88ec5cdd733e4240a81803105dc412d6c6708d53ab94fc248f4f553";

    fn check(
        action: Action,
        tags: &[[&str; 2]],
        spoil: impl Fn(Event) -> Event,
    ) -> Result<Token, &'static str> {
        let tags = tags.iter().map(|tag| Tag::parse(*tag).unwrap());
        let event = EventBuilder::new(Kind::BlossomAuth, "a file").tags(tags);
        let event = spoil(event.finalize(&Keys::generate()).unwrap());
        let value = format!("Nostr {}", BASE64.encode(event.as_json()));
        let headers = HeaderMap::from_iter([(header::AUTHORIZATION, value.parse().unwrap())]);
        Token::read(&headers, action, "Files.example.com", Timestamp::now()).unwrap()
    }

    #[test]
    fn takes_what_is_signed_for_this_server() {
        let later = (Timestamp::now().as_secs() + 60).to_string();
        let expiration = ["expiration", later.as_str()];
        let upload = [["t", "upload"], ["x", HASH], expiration];
        let token = check(Action::Upload, &upload, |event| event).unwrap();
        assert!(token.is_for(HASH) && !token.is_for(&HASH.replace('b', "c")));

        for (server, is_here) in [
            ("files.example.com", true),
            ("https://files.example.com/", true),
            ("files.example.com:443", true),
            ("example.com", false),
            ("files.example.com.evil.com", false),
        ] {
            let tags = [["t", "get"], ["server", server], expiration];
            let token = check(Action::Get, &tags, |event| event);
            assert_eq!(token.is_ok(), is_here, "{server}");
        }
        let get = check(Action::Get, &[["t", "get"], expiration], |event| event);
        assert!(get.unwrap().is_for(HASH), "one token for every file");
    }

    #[test]
    fn refuses_the_others() {
        let later = (Timestamp::now().as_secs() + 60).to_string();
        let expiration = ["expiration", later.as_str()];
        let (upload, x) = (["t", "upload"], ["x", HASH]);
        let refused: [(&[[&str; 2]], &str); 6] = [
            (&[upload, x], "the authorization has no expiration"),
            (
                &[upload, x, ["expiration", "1700000000"]],
                "the authorization expired",
            ),
            (
                &[["t", "delete"], x, expiration],
                "the authorization is for something else",
            ),
            (&[upload, expiration], "the authorization names no file"),
            (&[upload, x, expiration, ["p", "ab"]], "invalid p tag"),
            (
                &[upload, x, expiration, ["server", "other.example.com"]],
                "the authorization is for another server",
            ),
        ];
        for (tags, reason) in refused {
            let result = check(Action::Upload, tags, |event| event);
            assert_eq!(result.unwrap_err(), reason);
        }
        let forged = check(Action::Upload, &[upload, x, expiration], |mut event| {
            event.pubkey = Keys::generate().public_key();
            event
        });
        assert_eq!(forged.unwrap_err(), "invalid signature");
    }
}
