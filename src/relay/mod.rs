//! The inbox relay: it takes gift wraps for those who chose it, and shows each to its recipient only.

mod purge;
mod push;
mod read;
mod store;
mod write;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use nostr::prelude::*;
use nostr_database::NostrDatabase;
use nostr_lmdb::NostrLmdb;
use nostr_push_server::PushServer;
use nostr_push_server::limits::AddressLimiter;
use nostr_sdk::local_relay::{LocalRelay, LocalRelayBuilderNip42, RateLimit};
use serde_json::{Value, json};

pub use self::push::Timings;
use self::push::{Notifier, Verifier};
use self::read::ReadRules;
use self::store::InboxStore;
use self::write::WriteRules;
use crate::config::Config;
use crate::metrics::Metrics;

/// Where its events are, in the data folder.
pub const DIR: &str = "relay";

/// The largest NIP-44 ciphertext makes a wrap of 88 KB.
pub const MAX_EVENT_SIZE: usize = 96 * 1024;
const MAX_MESSAGE_SIZE: usize = 128 * 1024;

/// The event that gives someone an inbox here.
pub const INBOX: Kind = Kind::InboxRelays;
/// NIP-9a.
pub const PUSH_SUBSCRIPTION: Kind = Kind::Custom(30390);

pub struct InboxRelay {
    pub local: LocalRelay,
    store: Arc<InboxStore>,
    notifier: Arc<Notifier>,
    retention: Duration,
    name: String,
}

pub async fn open_events(data_dir: &Path) -> anyhow::Result<Arc<dyn NostrDatabase>> {
    let path = data_dir.join(DIR);
    std::fs::create_dir_all(&path).with_context(|| format!("cannot create {}", path.display()))?;
    // NIP-59 gives a wrap to its recipient, and NIP-62 has a date: the store knows neither
    let events = NostrLmdb::builder(path)
        .process_nip09(false)
        .process_nip62(false)
        .build()
        .await
        .context("cannot open the events of the relay")?;
    Ok(Arc::new(events))
}

impl InboxRelay {
    pub async fn open(
        config: &Config,
        push: Option<PushServer>,
        timings: Timings,
        metrics: Arc<Metrics>,
    ) -> anyhow::Result<Self> {
        let url = config.relay_url()?;
        let events = open_events(&config.data_dir).await?;
        let allow_private = config.relay.allow_private_callbacks || !config.https;
        let notifier = Arc::new(Notifier::new(
            events.clone(),
            url.clone(),
            push.clone(),
            allow_private,
            timings.clone(),
            metrics.clone(),
        )?);
        let store = Arc::new(InboxStore::new(events, url.clone(), notifier.clone()));
        let write = WriteRules {
            store: store.clone(),
            verifier: Verifier::new(push, allow_private, timings)?,
            events: AddressLimiter::new(config.relay.event_rate()),
            retention: config.relay.retention(),
            subscriptions_per_pubkey: config.relay.subscriptions_per_pubkey,
            metrics,
        };
        let local = LocalRelay::builder()
            .database(store.clone())
            .max_event_size(MAX_EVENT_SIZE)
            .max_websocket_message_size(MAX_MESSAGE_SIZE)
            // counted per address by the write rules instead
            .rate_limit(RateLimit {
                notes_per_minute: 100_000,
                ..RateLimit::default()
            })
            .write_policy(write)
            .query_policy(ReadRules)
            .nip42(LocalRelayBuilderNip42::on_demand().relay_url(url))
            .build();
        Ok(Self {
            local,
            store,
            notifier,
            retention: config.relay.retention(),
            name: config.relay.name.clone(),
        })
    }

    /// Deletes what is past its time.
    pub async fn purge(&self, now: Timestamp) -> anyhow::Result<usize> {
        let deleted = purge::purge(&*self.store.events, now, self.retention).await?;
        self.notifier.forget_deleted().await;
        self.store.forget_own_wraps();
        Ok(deleted)
    }

    pub async fn is_healthy(&self) -> bool {
        self.store
            .events
            .count(Filter::new().kind(INBOX).limit(1))
            .await
            .is_ok()
    }

    /// NIP-11.
    pub fn information(&self) -> Value {
        let days = self.retention.as_secs() / 86400;
        json!({
            "name": self.name,
            "description": format!(
                "Receives private messages (NIP-17) for those who name it in their kind 10050, shows \
                 each one to its recipient only, and deletes it after {days} days.",
            ),
            "software": env!("CARGO_PKG_REPOSITORY"),
            "version": env!("CARGO_PKG_VERSION"),
            "supported_nips": [1, 9, 11, 17, 40, 42, 45, 59, 62, 70, 77, "9a"],
            "limitation": {
                "max_message_length": MAX_MESSAGE_SIZE,
                "max_content_length": MAX_EVENT_SIZE,
                "max_subid_length": 250,
                "max_limit": 500,
                "default_limit": 500,
                "auth_required": false,
                "payment_required": false,
                "restricted_writes": true,
            },
        })
    }
}
