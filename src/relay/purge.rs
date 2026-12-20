use std::time::Duration;

use nostr::prelude::*;
use nostr_database::NostrDatabase;

use super::{INBOX, PUSH_SUBSCRIPTION};

const DAY: Duration = Duration::from_secs(24 * 3600);

/// A kind 62 stays whatever it says: it keeps what it deleted from coming back.
pub async fn purge(
    events: &dyn NostrDatabase,
    now: Timestamp,
    retention: Duration,
) -> anyhow::Result<usize> {
    let oldest = now - retention;
    let mut over: Vec<EventId> = Vec::new();

    let old = Filter::new()
        .kinds([Kind::GiftWrap, Kind::EventDeletion])
        .until(oldest);
    // Without its deletion, anyone who kept a public list could bring it back.
    over.extend(
        (events.query(old).await?.iter())
            .filter(|e| e.kind == Kind::GiftWrap || e.tags.coordinates().next().is_none())
            .map(|e| e.id),
    );

    let is_expired = |event: &&Event| event.is_expired_at(now);
    let lists = Filter::new().kinds([INBOX, PUSH_SUBSCRIPTION, Kind::EventDeletion]);
    over.extend(
        events
            .query(lists)
            .await?
            .iter()
            .filter(is_expired)
            .map(|e| e.id),
    );
    // Day by day, to never hold all the messages in memory.
    let mut day = oldest;
    while day <= now + DAY {
        let wraps = Filter::new()
            .kind(Kind::GiftWrap)
            .since(day)
            .until(day + DAY);
        over.extend(
            events
                .query(wraps)
                .await?
                .iter()
                .filter(is_expired)
                .map(|e| e.id),
        );
        day = day + DAY;
    }

    over.sort_unstable();
    over.dedup();
    for ids in over.chunks(500) {
        events
            .delete(Filter::new().ids(ids.iter().copied()))
            .await?;
    }
    Ok(over.len())
}
