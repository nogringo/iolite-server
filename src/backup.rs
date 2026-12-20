//! What is worth keeping: the keys, who has an inbox, their push subscriptions, and who asked to be forgotten.
//! Never the messages: a backup would keep them past their time.

use std::path::Path;

use anyhow::{Context, ensure};
use nostr::prelude::*;
use serde::{Deserialize, Serialize};

use crate::keys::{self, Keys};
use crate::relay::{self, INBOX, PUSH_SUBSCRIPTION};

/// The first line. The events follow, one per line.
#[derive(Serialize, Deserialize)]
struct Header {
    keys: Keys,
    /// Tells a backup that was cut short.
    events: usize,
}

pub struct Backup {
    pub text: String,
    pub events: usize,
}

/// Can run next to the server.
pub async fn save(data_dir: &Path) -> anyhow::Result<Backup> {
    let keys =
        Keys::load(data_dir)?.with_context(|| format!("{} has no keys", data_dir.display()))?;
    let events = relay::open_events(data_dir).await?;
    let kept = Filter::new().kinds([INBOX, PUSH_SUBSCRIPTION, Kind::RequestToVanish]);
    let events = events.query(kept).await?;

    let header = Header {
        keys,
        events: events.len(),
    };
    let mut text = serde_json::to_string(&header)? + "\n";
    for event in &events {
        text += &event.as_json();
        text += "\n";
    }
    Ok(Backup {
        text,
        events: events.len(),
    })
}

/// Into a data folder that has nothing yet.
pub async fn restore(backup: &str, data_dir: &Path) -> anyhow::Result<usize> {
    let mut lines = backup.lines();
    // the error of serde would show the keys
    let header: Header = serde_json::from_str(lines.next().unwrap_or_default())
        .map_err(|_| anyhow::anyhow!("this is not a backup of iolite-server"))?;
    let mut events = Vec::new();
    for (i, line) in lines.enumerate() {
        let event = Event::from_json(line).with_context(|| format!("line {}", i + 2))?;
        event.verify().with_context(|| format!("line {}", i + 2))?;
        events.push(event);
    }
    ensure!(
        events.len() == header.events,
        "the backup is cut short: {} events out of {}",
        events.len(),
        header.events
    );
    ensure!(
        !data_dir.join(keys::FILE).exists() && !data_dir.join(relay::DIR).exists(),
        "{} already has data",
        data_dir.display()
    );
    std::fs::create_dir_all(data_dir)?;
    header.keys.save(data_dir)?;
    let store = relay::open_events(data_dir).await?;
    for event in &events {
        store.save_event(event).await?;
    }
    Ok(events.len())
}
