//! The inbox relay: it takes gift wraps for those who chose it, and shows each to its recipient only.
//! It also keeps the data of apps, and shows it to its author only.

mod calls;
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
use nostr_sdk::local_relay::{LocalRelay, LocalRelayBuilderNip42, RateLimit, WritePolicyResult};
use serde_json::{Value, json};

pub use self::push::Timings;
use self::push::{Notifier, Verifier};
use self::read::ReadRules;
use self::store::InboxStore;
use self::write::{ClientRules, WriteRules};
use crate::blocks::Blocks;
use crate::config::Config;
use crate::limits::Quota;
use crate::metrics::{Metrics, Stored};

/// Where its events are, in the data folder.
pub const DIR: &str = "relay";

/// How large the file of its events can grow: what the configuration allows, and room to delete.
const MAP_SIZE: usize = 64 << 30;

/// The largest NIP-44 ciphertext makes a wrap of 88 KB.
pub const MAX_EVENT_SIZE: usize = 96 * 1024;
const MAX_MESSAGE_SIZE: usize = 128 * 1024;

/// The event that gives someone an inbox here.
pub const INBOX: Kind = Kind::InboxRelays;
/// NIP-AC: the ephemeral gift wrap of what sets up a call.
pub const CALL: Kind = Kind::Custom(21059);
/// NIP-9a.
pub const PUSH_SUBSCRIPTION: Kind = Kind::Custom(30390);
/// NIP-78: what an app keeps for its user, for good and by name.
pub const APP_DATA: [Kind; 2] = [Kind::Custom(78), Kind::ApplicationSpecificData];

/// A push server that others run, and that fails.
pub struct FailingHost {
    pub host: String,
    /// In a row.
    pub failures: u32,
}

pub struct InboxRelay {
    pub local: LocalRelay,
    rules: Arc<WriteRules>,
    store: Arc<InboxStore>,
    notifier: Arc<Notifier>,
    retention: Duration,
    name: String,
    icon: String,
    operator: Option<PublicKey>,
    turn_url: Option<String>,
}

pub async fn open_events(data_dir: &Path) -> anyhow::Result<Arc<dyn NostrDatabase>> {
    let path = data_dir.join(DIR);
    std::fs::create_dir_all(&path).with_context(|| format!("cannot create {}", path.display()))?;
    // NIP-59 gives a wrap to its recipient, and NIP-62 has a date: the store knows neither
    let events = NostrLmdb::builder(path)
        .map_size(MAP_SIZE)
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
        blocks: Arc<Blocks>,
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
        let rules = Arc::new(WriteRules {
            store: store.clone(),
            verifier: Verifier::new(push, allow_private, timings)?,
            blocks,
            events: AddressLimiter::new(config.relay.event_rate()),
            sent: Quota::new(config.relay.bytes_per_address.0),
            received: Quota::new(config.relay.bytes_per_recipient.0),
            data_sent: Quota::new(config.relay.data_bytes_per_address.0),
            max_storage: config.relay.max_storage.0,
            max_data_storage: config.relay.max_data_storage.0,
            retention: config.relay.retention(),
            subscriptions_per_pubkey: config.relay.subscriptions_per_pubkey,
            metrics,
        });
        let local = LocalRelay::builder()
            .database(store.clone())
            .max_event_size(MAX_EVENT_SIZE)
            .max_websocket_message_size(MAX_MESSAGE_SIZE)
            // counted per address by the write rules instead
            .rate_limit(RateLimit {
                notes_per_minute: 100_000,
                ..RateLimit::default()
            })
            .write_policy(ClientRules(rules.clone()))
            .query_policy(ReadRules)
            .nip42(LocalRelayBuilderNip42::on_demand().relay_url(url))
            .build();
        Ok(Self {
            local,
            rules,
            store,
            notifier,
            retention: config.relay.retention(),
            name: config.relay.name.clone(),
            icon: config.icon_url(),
            operator: config.operator_key()?,
            turn_url: config.turn.enabled.then(|| config.turn_url()),
        })
    }

    /// What another service of this program sends, and what the relay answers. The rules are those of a
    /// connection, but for the limits of an address.
    pub async fn publish(&self, event: Event) -> Result<String, String> {
        if event.as_json().len() > MAX_EVENT_SIZE {
            return Err("blocked: the event is too large".into());
        }
        if event.is_expired() {
            return Err("blocked: the event is expired".into());
        }
        if event.is_protected() {
            return Err("blocked: only its author may send this event".into());
        }
        if event.verify().is_err() {
            return Err("invalid: wrong id or signature".into());
        }
        if let WritePolicyResult::Reject {
            prefix,
            message,
            status,
        } = self.rules.admit(&event, None, None).await
        {
            let answer = format!("{prefix}: {message}");
            return if status { Ok(answer) } else { Err(answer) };
        }
        match self.local.add_event(event).await {
            Ok(status) if status.is_success() => Ok(String::new()),
            Ok(_) => Err("error: the event was not kept".into()),
            Err(e) => {
                tracing::error!("cannot save an event: {e}");
                Err("error: internal error".into())
            }
        }
    }

    /// Deletes what is past its time.
    pub async fn purge(&self, now: Timestamp) -> anyhow::Result<usize> {
        let deleted = self.store.purge(now, self.retention).await?;
        self.notifier.forget_deleted().await;
        self.store.forget_own_wraps();
        self.store.calls.forget_old();
        Ok(deleted)
    }

    /// The messages.
    pub fn stored(&self) -> Stored {
        let held = self.store.messages.total();
        Stored {
            count: held.count,
            bytes: held.bytes,
            max_bytes: self.rules.max_storage,
        }
    }

    /// The data of apps, with its deletions. What is neither that nor a message takes next to nothing.
    pub fn stored_data(&self) -> Stored {
        let held = self.store.data.total();
        Stored {
            count: held.count,
            bytes: held.bytes,
            max_bytes: self.rules.max_data_storage,
        }
    }

    pub async fn has_inbox(&self, pubkey: PublicKey) -> anyhow::Result<bool> {
        Ok(self.store.has_inbox(pubkey).await?)
    }

    pub async fn inboxes(&self) -> anyhow::Result<usize> {
        Ok(self.store.events.count(Filter::new().kind(INBOX)).await?)
    }

    pub async fn push_subscriptions(&self) -> anyhow::Result<usize> {
        let all = Filter::new().kind(PUSH_SUBSCRIPTION);
        Ok(self.store.events.count(all).await?)
    }

    /// The push servers of others that fail, those that failed the most first.
    pub fn failing_push_servers(&self) -> Vec<FailingHost> {
        self.notifier.failing()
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
        let mut information = json!({
            "name": self.name,
            // apps cut a longer one
            "description": format!(
                "Keeps private messages for {days} days, and app data. Shows each to its owner only.",
            ),
            "icon": self.icon,
            "software": env!("CARGO_PKG_REPOSITORY"),
            "version": env!("CARGO_PKG_VERSION"),
            "supported_nips": [1, 9, 11, 17, 40, 42, 45, 59, 62, 70, 77, 78, "9a"],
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
        });
        if let Some(operator) = self.operator {
            information["pubkey"] = operator.to_hex().into();
        }
        // Not in NIP-11: where the apps of who has an inbox here find a relay for their calls.
        if let Some(url) = &self.turn_url {
            information["turn"] = url.as_str().into();
        }
        information
    }
}
