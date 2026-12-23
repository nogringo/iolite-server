use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use nostr::prelude::PublicKey;

/// How long one may open relays. Those it opened stay as long as the call.
const LIFETIME: Duration = Duration::from_secs(600);

struct Credential {
    owner: PublicKey,
    password: String,
    expires: Instant,
}

pub struct Given {
    pub username: String,
    pub password: String,
    pub lasts: Duration,
}

/// What opens a relay, for a while. The username travels in clear, so it says nothing of its owner.
#[derive(Default)]
pub struct Credentials {
    given: Mutex<HashMap<String, Credential>>,
}

impl Credentials {
    /// The same for the devices of one person that ask at about the same time.
    pub fn give(&self, owner: PublicKey, now: Instant) -> anyhow::Result<Given> {
        let mut given = self.given.lock().unwrap();
        given.retain(|_, credential| credential.expires > now);
        let is_recent = |c: &Credential| c.owner == owner && c.expires >= now + LIFETIME / 2;
        if let Some((username, credential)) = given.iter().find(|(_, c)| is_recent(c)) {
            return Ok(Given {
                username: username.clone(),
                password: credential.password.clone(),
                lasts: credential.expires - now,
            });
        }
        let (username, password) = (random()?, random()?);
        given.insert(
            username.clone(),
            Credential {
                owner,
                password: password.clone(),
                expires: now + LIFETIME,
            },
        );
        Ok(Given {
            username,
            password,
            lasts: LIFETIME,
        })
    }

    /// Whose it is, with the password.
    pub fn find(&self, username: &str, now: Instant) -> Option<(PublicKey, String)> {
        let given = self.given.lock().unwrap();
        let credential = given.get(username).filter(|c| c.expires > now)?;
        Some((credential.owner, credential.password.clone()))
    }
}

fn random() -> anyhow::Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::prelude::Keys;

    #[test]
    fn last_a_few_minutes() {
        let (credentials, start) = (Credentials::default(), Instant::now());
        let (alice, bob) = (Keys::generate().public_key(), Keys::generate().public_key());
        let first = credentials.give(alice, start).unwrap();
        let found = credentials.find(&first.username, start);
        assert_eq!(found, Some((alice, first.password.clone())));
        assert!(
            credentials
                .find(&first.username, start + LIFETIME)
                .is_none()
        );

        let again = credentials.give(alice, start + LIFETIME / 2).unwrap();
        assert_eq!(again.username, first.username);
        assert_eq!(again.lasts, LIFETIME / 2);
        let later = start + LIFETIME * 2 / 3;
        let next = credentials.give(alice, later).unwrap();
        assert_ne!(next.username, first.username);
        assert_ne!(next.password, first.password);
        assert_ne!(
            credentials.give(bob, later).unwrap().username,
            next.username
        );

        credentials.give(bob, start + LIFETIME * 3).unwrap();
        assert_eq!(credentials.given.lock().unwrap().len(), 1);
    }
}
