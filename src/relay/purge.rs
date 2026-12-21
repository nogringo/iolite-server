use std::collections::HashSet;
use std::time::Duration;

use nostr::prelude::*;
use nostr_database::NostrDatabase;

use super::store::{is_data, size_on_disk};
use super::{APP_DATA, INBOX, PUSH_SUBSCRIPTION};

const DAY: Duration = Duration::from_secs(24 * 3600);

/// How many events are read at once, unless more have the same date.
const PAGE: usize = 1000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tally {
    pub count: u64,
    pub bytes: u64,
}

impl Tally {
    fn add(&mut self, event: &Event) {
        self.count += 1;
        self.bytes += size_on_disk(event);
    }
}

pub struct Purged {
    pub deleted: usize,
    /// What stays.
    pub messages: Tally,
    pub data: Tally,
}

/// A kind 62 stays whatever it says: it keeps what it deleted from coming back.
pub async fn purge(
    events: &dyn NostrDatabase,
    now: Timestamp,
    retention: Duration,
) -> anyhow::Result<Purged> {
    let oldest = now - retention;
    let mut over: Vec<EventId> = Vec::new();

    let old = Filter::new().kind(Kind::GiftWrap).until(oldest);
    over.extend(events.query(old).await?.iter().map(|e| e.id));

    let lists = Filter::new().kinds([INBOX, PUSH_SUBSCRIPTION]);
    over.extend(
        (events.query(lists).await?.iter())
            .filter(|event| event.is_expired_at(now))
            .map(|e| e.id),
    );

    let (mut data, mut unclear) = (Tally::default(), Vec::new());
    let kept = Filter::new().kinds([APP_DATA[0], APP_DATA[1], Kind::EventDeletion]);
    for_each(events, kept, PAGE, |event| {
        if event.is_expired_at(now) {
            over.push(event.id);
        } else if is_data(event) {
            data.add(event);
        } else if event.created_at <= oldest && event.tags.coordinates().next().is_none() {
            // Those with an address stay: anyone who kept a public list could bring it back.
            match event.tags.iter().any(|tag| tag.kind() == "k") {
                true => over.push(event.id),
                false => unclear.push(event.clone()),
            }
        }
    })
    .await?;
    for deletion in unclear {
        let theirs = Filter::new().kinds(APP_DATA).author(deletion.pubkey);
        match events.query(theirs.limit(1)).await?.is_empty() {
            true => over.push(deletion.id),
            false => data.add(&deletion),
        }
    }

    // Day by day, to never hold all the messages in memory.
    let mut messages = Tally::default();
    let mut day = oldest + Duration::from_secs(1);
    while day <= now + DAY {
        let wraps = Filter::new()
            .kind(Kind::GiftWrap)
            .since(day)
            .until(Timestamp::from_secs((day + DAY).as_secs() - 1));
        for wrap in events.query(wraps).await? {
            if wrap.is_expired_at(now) {
                over.push(wrap.id);
            } else {
                messages.add(&wrap);
            }
        }
        day = day + DAY;
    }

    over.sort_unstable();
    over.dedup();
    for ids in over.chunks(500) {
        events
            .delete(Filter::new().ids(ids.iter().copied()))
            .await?;
    }
    Ok(Purged {
        deleted: over.len(),
        messages,
        data,
    })
}

/// Page by page, from the newest: these events may have any date.
async fn for_each(
    events: &dyn NostrDatabase,
    filter: Filter,
    page_size: usize,
    mut see: impl FnMut(&Event),
) -> anyhow::Result<()> {
    let (mut until, mut limit) = (Timestamp::max(), page_size);
    // Those of the second where the last page was cut.
    let mut seen: HashSet<EventId> = HashSet::new();
    loop {
        let page = events
            .query(filter.clone().until(until).limit(limit))
            .await?;
        for event in &page {
            if !seen.contains(&event.id) {
                see(event);
            }
        }
        let Some(oldest) = page.iter().map(|event| event.created_at).min() else {
            return Ok(());
        };
        if page.len() < limit {
            return Ok(());
        }
        if oldest == until {
            limit *= 2;
        } else {
            (until, limit) = (oldest, page_size);
            seen.clear();
        }
        let cut = page.iter().filter(|event| event.created_at == oldest);
        seen.extend(cut.map(|event| event.id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sees_each_event_once_even_with_one_date_for_many() {
        let dir = tempfile::tempdir().unwrap();
        let events = super::super::open_events(dir.path()).await.unwrap();
        let keys = Keys::generate();
        let dates = [9, 8, 8, 8, 8, 8, 8, 8, 7, 7, 3, 2, 2, 2, 1];
        let mut saved = HashSet::new();
        for (i, at) in dates.into_iter().enumerate() {
            let event = EventBuilder::new(APP_DATA[0], i.to_string())
                .custom_created_at(Timestamp::from(at))
                .finalize(&keys)
                .unwrap();
            events.save_event(&event).await.unwrap();
            saved.insert(event.id);
        }
        for page_size in [1, 2, 3, 5, 15, 100] {
            let mut seen = Vec::new();
            let all = Filter::new().kinds(APP_DATA);
            for_each(&*events, all, page_size, |event| seen.push(event.id))
                .await
                .unwrap();
            assert_eq!(seen.len(), dates.len(), "{page_size}");
            assert_eq!(HashSet::from_iter(seen), saved, "{page_size}");
        }
    }
}
