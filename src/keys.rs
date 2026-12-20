use std::io::Write;
use std::path::Path;

use anyhow::{Context, bail};
use nostr_push_server::config::KeysFile;
use serde::{Deserialize, Serialize};

pub const FILE: &str = "keys.toml";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Keys {
    pub push: KeysFile,
}

impl Keys {
    /// Makes them at the first start. Never next to data that older keys made: losing those must not go unseen.
    pub fn load_or_create(data_dir: &Path) -> anyhow::Result<Self> {
        if let Some(keys) = Self::load(data_dir)? {
            return Ok(keys);
        }
        let path = data_dir.join(FILE);
        if data_dir.join(crate::relay::DIR).exists() {
            bail!(
                "{} is missing, and {} has data: put back the keys it was used with",
                path.display(),
                data_dir.display()
            );
        }
        let keys = Self {
            push: KeysFile::generate()?,
        };
        keys.save(data_dir)?;
        tracing::info!("made new keys in {}, keep a copy of them", path.display());
        Ok(keys)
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
    }

    #[test]
    fn never_replaces_lost_keys() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(crate::relay::DIR)).unwrap();
        assert!(Keys::load_or_create(dir.path()).is_err());
        assert!(!dir.path().join(FILE).exists());
    }
}
