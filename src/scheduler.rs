//! scheduler-dvm inside this server: it holds the messages to send later, on a relay of its own.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use nostr::prelude::*;
use nostr_push_server::limits::{AddressLimiter, network_of};
use scheduler_dvm::clock::SystemClock;
use scheduler_dvm::config::{AdminConfig, Config as DvmConfig};
use scheduler_dvm::jobs::Rejection;
use scheduler_dvm::publisher::Outcome;
use scheduler_dvm::settings::Settings;
use scheduler_dvm::{Dvm, Host, HostRelay};

use crate::blocks::Blocks;
use crate::config::Config;
use crate::limits::Quota;
use crate::relay::InboxRelay;

/// Where its requests are, in the data folder.
pub const DIR: &str = "scheduler";

pub fn dir(data_dir: &Path) -> PathBuf {
    data_dir.join(DIR)
}

pub async fn open(
    config: &Config,
    keys: Keys,
    inbox: Option<Arc<InboxRelay>>,
    blocks: Arc<Blocks>,
) -> anyhow::Result<Dvm> {
    let settings = Settings {
        allow_private_relays: !config.https,
        ..Settings::initial(!config.scheduler.announce)
    };
    let relay_url = config.relay_url()?;
    let inside = inbox.map(|inbox| {
        HostRelay::new(relay_url, move |event| {
            let inbox = inbox.clone();
            async move {
                match inbox.publish(event).await {
                    Ok(message) => Outcome::Accepted(message),
                    Err(message) => Outcome::Rejected(message),
                }
            }
        })
    });
    // Its requests are signed by keys made for them: only their address can be counted.
    let events = AddressLimiter::new(config.relay.event_rate());
    let bytes = Quota::new(config.scheduler.bytes_per_address.0);
    let host = Host {
        settings: Some(settings),
        relay: inside,
        admit: Some(Arc::new(move |event, ip| {
            if blocks.has_address(ip) || blocks.has_pubkey(&event.pubkey) {
                return Err(Rejection::blocked("not welcome here"));
            }
            let (now, size) = (Instant::now(), event.as_json().len() as u64);
            match events.allow(ip, now) && bytes.take(network_of(ip), size, now) {
                true => Ok(()),
                false => Err(Rejection::rate_limited("slow down")),
            }
        })),
    };
    let dvm = DvmConfig {
        listen: config.listen,
        public_url: config.scheduler_url()?.to_string(),
        data_dir: dir(&config.data_dir),
        secret_key_file: None,
        admins: vec![],
        trust_proxy_headers: config.trust_proxy_headers,
        metrics_token: None,
        publish_proxy: config.scheduler.publish_proxy.clone(),
        unlisted: !config.scheduler.announce,
        admin: AdminConfig::default(),
    };
    Dvm::open(&dvm, keys, Arc::new(SystemClock), host).await
}
