use std::io::Write;
use std::path::Path;

use anyhow::{Context, bail, ensure};
use nostr::prelude::{Keys as NostrKeys, PublicKey};
use nostr_push_server::config::KeysFile;
use serde::{Deserialize, Serialize};

pub const FILE: &str = "keys.toml";

/// What keys are useless without, in the data folder.
const DATA: [&str; 3] = [crate::relay::DIR, crate::scheduler::DIR, crate::files::DIR];

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Keys {
    /// In hex. A server that started before there was a scheduler has none yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scheduler: Option<String>,
    pub push: KeysFile,
}

impl Keys {
    /// Makes them at the first start. Never next to data that older keys made: losing those must not go unseen.
    pub fn load_or_create(data_dir: &Path) -> anyhow::Result<Self> {
        let path = data_dir.join(FILE);
        if let Some(mut keys) = Self::load(data_dir)? {
            if keys.scheduler.is_none() {
                ensure!(
                    !crate::scheduler::dir(data_dir).exists(),
                    "{} has no key for the scheduler, which has data",
                    path.display()
                );
                keys.scheduler = Some(new_secret());
                let aside = data_dir.join("keys.toml.new");
                let _ = std::fs::remove_file(&aside);
                write_private(&aside, toml::to_string(&keys)?.as_bytes())?;
                std::fs::rename(&aside, &path)?;
                tracing::info!("made a key for the scheduler in {}", path.display());
            }
            return Ok(keys);
        }
        if DATA.iter().any(|dir| data_dir.join(dir).exists()) {
            bail!(
                "{} is missing, and {} has data: put back the keys it was used with",
                path.display(),
                data_dir.display()
            );
        }
        let keys = Self {
            scheduler: Some(new_secret()),
            push: KeysFile::generate()?,
        };
        keys.save(data_dir)?;
        tracing::info!("made new keys in {}, keep a copy of them", path.display());
        Ok(keys)
    }

    pub fn scheduler(&self) -> anyhow::Result<NostrKeys> {
        let secret = self.scheduler.as_deref().unwrap_or_default();
        NostrKeys::parse(secret)
            .map_err(|_| anyhow::anyhow!("invalid key of the scheduler in {FILE}"))
    }

    pub fn load(data_dir: &Path) -> anyhow::Result<Option<Self>> {
        let path = data_dir.join(FILE);
        match std::fs::read_to_string(&path) {
            // the error of toml would show the line, and the key in it
            Ok(text) => toml::from_str(&text)
                .map(Some)
                .map_err(|_| anyhow::anyhow!("invalid {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    pub fn save(&self, data_dir: &Path) -> anyhow::Result<()> {
        let text = toml::to_string(self)?;
        write_private(&data_dir.join(FILE), text.as_bytes())
    }
}

/// An npub, or a pubkey in hex. nostr 0.45 takes a hex of any length, and fills it with zeros.
pub fn parse_pubkey(text: &str) -> Option<PublicKey> {
    let is_whole = text.len() == 64 || text.starts_with("npub1");
    PublicKey::parse(text).ok().filter(|_| is_whole)
}

fn new_secret() -> String {
    NostrKeys::generate().secret_key().to_secret_hex()
}

/// Only its owner reads the file. Refuses to write over another.
fn write_private(path: &Path, content: &[u8]) -> anyhow::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options
        .open(path)
        .with_context(|| format!("cannot create {}", path.display()))?;
    file.write_all(content)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn makes_keys_once() {
        let dir = tempfile::tempdir().unwrap();
        let made = Keys::load_or_create(dir.path()).unwrap();
        let read = Keys::load_or_create(dir.path()).unwrap();
        assert_eq!(made.push.sealing_keys, read.push.sealing_keys);
        assert_eq!(made.push.vapid_private_key, read.push.vapid_private_key);
        assert_eq!(made.scheduler().unwrap(), read.scheduler().unwrap());
    }

    #[test]
    fn adds_the_key_an_older_server_did_not_need() {
        let dir = tempfile::tempdir().unwrap();
        let older = Keys {
            scheduler: None,
            push: KeysFile::generate().unwrap(),
        };
        older.save(dir.path()).unwrap();
        let keys = Keys::load_or_create(dir.path()).unwrap();
        assert_eq!(keys.push.sealing_keys, older.push.sealing_keys);
        let again = Keys::load_or_create(dir.path()).unwrap();
        assert_eq!(keys.scheduler().unwrap(), again.scheduler().unwrap());

        let path = dir.path().join(FILE);
        std::fs::remove_file(&path).unwrap();
        older.save(dir.path()).unwrap();
        std::fs::create_dir(crate::scheduler::dir(dir.path())).unwrap();
        assert!(Keys::load_or_create(dir.path()).is_err());
    }

    #[test]
    fn never_replaces_lost_keys() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(crate::files::DIR)).unwrap();
        assert!(Keys::load_or_create(dir.path()).is_err());
        assert!(!dir.path().join(FILE).exists());
    }
}
