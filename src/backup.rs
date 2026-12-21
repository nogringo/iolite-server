//! What is worth keeping: the keys, who has an inbox, their push subscriptions, who asked to be forgotten,
//! the messages to send later, and who is shut out.
//! Never the messages nor the files that are here: a backup would keep them past their time. Nor the data of
//! apps, which is too large for one text, and would keep what its author deletes.

use std::path::Path;

use anyhow::{Context, ensure};
use nostr::prelude::*;
use scheduler_dvm::jobs::job_request_kind;
use serde::{Deserialize, Serialize};

use crate::blocks::{self, Block};
use crate::keys::{self, Keys};
use crate::relay::{self, INBOX, PUSH_SUBSCRIPTION};
use crate::{files, scheduler};

/// The first line. The events follow, one per line.
#[derive(Serialize, Deserialize)]
struct Header {
    keys: Keys,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    blocks: Vec<Block>,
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
    let mut events: Vec<Event> = events.query(kept).await?.into_iter().collect();
    events.extend(scheduler_dvm::backup::pending_requests(&scheduler::dir(data_dir)).await?);

    let header = Header {
        keys,
        blocks: blocks::read(data_dir)?,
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
    let data = [
        keys::FILE,
        blocks::FILE,
        relay::DIR,
        scheduler::DIR,
        files::DIR,
    ];
    ensure!(
        !data.iter().any(|name| data_dir.join(name).exists()),
        "{} already has data",
        data_dir.display()
    );
    crate::create_data_dir(data_dir)?;
    header.keys.save(data_dir)?;
    if !header.blocks.is_empty() {
        blocks::write(&data_dir.join(blocks::FILE), &header.blocks)?;
    }
    let (requests, others): (Vec<Event>, Vec<Event>) =
        (events.iter().cloned()).partition(|event| event.kind == job_request_kind());
    let store = relay::open_events(data_dir).await?;
    for event in &others {
        store.save_event(event).await?;
    }
    if !requests.is_empty() {
        let dir = scheduler::dir(data_dir);
        scheduler_dvm::backup::restore_requests(&dir, &requests).await?;
    }
    Ok(events.len())
}
