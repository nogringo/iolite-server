//! The file server: the small part of Blossom that encrypted files need.

mod content;
mod http;
mod store;
mod token;

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use nostr::types::Timestamp;

use self::store::Store;
use crate::blocks::Blocks;
use crate::config::Config;
use crate::limits::Quota;
use crate::metrics::{Metrics, Stored};

/// Where they are, in the data folder.
pub const DIR: &str = "files";

pub fn dir(data_dir: &Path) -> PathBuf {
    data_dir.join(DIR)
}

/// The tag that AES-GCM and ChaCha20-Poly1305 add to what they encrypt.
const ENCRYPTION_TAG: u64 = 16;

#[derive(Debug, Clone)]
pub struct Timings {
    /// An upload that sends nothing for this long is over.
    pub silence: Duration,
    pub upload: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            silence: Duration::from_secs(30),
            upload: Duration::from_secs(3600),
        }
    }
}

pub struct FileServer {
    store: Store,
    blocks: Arc<Blocks>,
    sent: Quota<IpAddr>,
    domain: String,
    url: String,
    trust_proxy_headers: bool,
    max_file: u64,
    max_storage: u64,
    timings: Timings,
    metrics: Arc<Metrics>,
}

impl FileServer {
    pub async fn open(
        config: &Config,
        blocks: Arc<Blocks>,
        timings: Timings,
        metrics: Arc<Metrics>,
    ) -> anyhow::Result<Self> {
        let max_storage = config.files.max_storage.0;
        let retention = config.files.retention();
        Ok(Self {
            store: Store::open(dir(&config.data_dir), max_storage, retention).await?,
            blocks,
            sent: Quota::new(config.files.bytes_per_address.0),
            domain: config.domain.clone(),
            url: config.http_url(),
            trust_proxy_headers: config.trust_proxy_headers,
            max_file: config.files.max_file.0 + ENCRYPTION_TAG,
            max_storage,
            timings,
            metrics,
        })
    }

    /// BUD-01 wants it at the root of the domain.
    pub fn router(self: &Arc<Self>) -> Router {
        http::router(self.clone())
    }

    pub fn stored(&self) -> Stored {
        let (count, bytes) = self.store.stored();
        Stored {
            count,
            bytes,
            max_bytes: self.max_storage,
        }
    }

    /// Deletes what is past its time.
    pub async fn purge(&self, now: Timestamp) -> anyhow::Result<usize> {
        self.store.purge(now).await
    }

    pub async fn is_healthy(&self) -> bool {
        self.store.is_healthy().await
    }

    pub async fn close(&self) {
        self.store.close().await;
    }
}
