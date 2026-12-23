use std::collections::{BTreeSet, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nostr::nips::nip62;
use nostr::prelude::*;
use nostr_database::error::Error;
use nostr_database::{DatabaseEventStatus, Features, NostrDatabase, SaveEventStatus};

use super::calls::Calls;
use super::purge::{self, Tally};
use super::push::Notifier;
use super::{APP_DATA, CALL, INBOX, PUSH_SUBSCRIPTION};

/// The events of the relay, with the deletions of NIP-59 and NIP-62 and the push of NIP-9a.
pub struct InboxStore {
    pub events: Arc<dyn NostrDatabase>,
    url: RelayUrl,
    notifier: Arc<Notifier>,
    /// Wraps about to be saved, whose recipient sent them.
    own_wraps: Mutex<HashSet<EventId>>,
    pub messages: Held,
    pub data: Held,
    pub calls: Calls,
}

/// What the store has of something: at the last purge, and what came since.
#[derive(Default)]
pub struct Held {
    counted: Counter,
    added: Counter,
}

#[derive(Default)]
struct Counter {
    count: AtomicU64,
    bytes: AtomicU64,
}

impl Counter {
    fn get(&self) -> Tally {
        Tally {
            count: self.count.load(Relaxed),
            bytes: self.bytes.load(Relaxed),
        }
    }
}

impl Held {
    pub fn total(&self) -> Tally {
        let (counted, added) = (self.counted.get(), self.added.get());
        Tally {
            count: counted.count + added.count,
            bytes: counted.bytes + added.bytes,
        }
    }

    fn add(&self, event: &Event) {
        self.added.count.fetch_add(1, Relaxed);
        self.added.bytes.fetch_add(size_on_disk(event), Relaxed);
    }

    /// `before` is what had been added when the count began.
    fn recount(&self, left: Tally, before: Tally) {
        self.counted.count.store(left.count, Relaxed);
        self.counted.bytes.store(left.bytes, Relaxed);
        self.added.count.fetch_sub(before.count, Relaxed);
        self.added.bytes.fetch_sub(before.bytes, Relaxed);
    }
}

/// At least what an event takes in the store, which gives whole pages to all but the smallest.
pub fn size_on_disk(event: &Event) -> u64 {
    const PAGE: u64 = 4096;
    (event.as_json().len() as u64).next_multiple_of(PAGE)
}

/// What stays until its author deletes it: the data of an app, and the deletions that keep it away.
pub fn is_data(event: &Event) -> bool {
    APP_DATA.contains(&event.kind) || event.kind == Kind::EventDeletion && names_data(event)
}

/// Whether `deletion` says that it is about the data of an app, in a `k` or an `a` tag.
pub fn names_data(deletion: &Event) -> bool {
    let of_data = |tag: &Tag| {
        let kind = tag.content().and_then(|kind| kind.parse::<u16>().ok());
        tag.kind() == "k" && kind.is_some_and(|kind| APP_DATA.contains(&Kind::from(kind)))
    };
    deletion.tags.iter().any(of_data)
        || (deletion.tags.coordinates()).any(|address| APP_DATA.contains(&address.kind))
}

/// Who may read and delete `event`: a wrap is its recipient's, not its signer's.
pub fn owner_of(event: &Event) -> Option<PublicKey> {
    match event.kind {
        kind if kind == Kind::GiftWrap || kind == CALL => event.tags.public_keys().next(),
        _ => Some(event.pubkey),
    }
}

/// Finds what `pubkey` has here. The wraps it signed are not among them.
pub fn all_of(pubkey: PublicKey) -> [Filter; 2] {
    let own = [
        INBOX,
        PUSH_SUBSCRIPTION,
        Kind::EventDeletion,
        Kind::RequestToVanish,
        APP_DATA[0],
        APP_DATA[1],
    ];
    [
        Filter::new().kinds(own).author(pubkey),
        Filter::new().kind(Kind::GiftWrap).pubkey(pubkey),
    ]
}

impl InboxStore {
    pub fn new(events: Arc<dyn NostrDatabase>, url: RelayUrl, notifier: Arc<Notifier>) -> Self {
        Self {
            events,
            url,
            notifier,
            own_wraps: Mutex::default(),
            messages: Held::default(),
            data: Held::default(),
            calls: Calls::default(),
        }
    }

    /// Keeps the wrap of a call for a while and wakes the devices of its recipient. False when there is no
    /// room. `is_own` when the recipient sent it.
    pub fn keep_call(&self, wrap: &Event, is_own: bool) -> bool {
        let kept = self.calls.keep(wrap, Instant::now());
        if kept {
            self.notifier.announce(wrap.clone(), is_own);
        }
        kept
    }

    /// Deletes what is past its time, and counts what is left.
    pub async fn purge(&self, now: Timestamp, retention: Duration) -> anyhow::Result<usize> {
        // What comes in the meantime may be counted twice until the next purge, never missed.
        let (messages, data) = (self.messages.added.get(), self.data.added.get());
        let purged = purge::purge(&*self.events, now, retention).await?;
        self.messages.recount(purged.messages, messages);
        self.data.recount(purged.data, data);
        Ok(purged.deleted)
    }

    pub fn is_named_by(&self, event: &Event) -> bool {
        let names_it = |tag: &Tag| {
            tag.kind() == "relay"
                && tag
                    .content()
                    .and_then(|url| RelayUrl::parse(url).ok())
                    .as_ref()
                    == Some(&self.url)
        };
        event.tags.iter().any(names_it)
    }

    pub fn is_vanish_request(&self, event: &Event) -> bool {
        nip62::is_valid_vanish_request_for_relay(event.tags.as_slice(), Some(&self.url))
    }

    pub async fn latest(&self, filter: Filter) -> Result<Option<Event>, Error> {
        Ok(self.events.query(filter.limit(1)).await?.into_iter().next())
    }

    pub async fn has(&self, filter: Filter) -> Result<bool, Error> {
        Ok(self.latest(filter).await?.is_some())
    }

    pub async fn has_inbox(&self, pubkey: PublicKey) -> Result<bool, Error> {
        let list = self
            .latest(Filter::new().kind(INBOX).author(pubkey))
            .await?;
        Ok(list.is_some_and(|list| !list.is_expired() && self.is_named_by(&list)))
    }

    /// Whether `pubkey` asked to delete all they had at `date`.
    pub async fn vanished_after(&self, pubkey: PublicKey, date: Timestamp) -> Result<bool, Error> {
        let requests = Filter::new().kind(Kind::RequestToVanish).author(pubkey);
        self.has(requests.since(date)).await
    }

    /// Whether its owner deleted `event`, or all they had when it was made.
    pub async fn is_deleted(&self, event: &Event) -> Result<bool, Error> {
        let Some(owner) = owner_of(event) else {
            return Ok(false);
        };
        let by_owner = |kind| Filter::new().kind(kind).author(owner);
        if self.vanished_after(owner, event.created_at).await? {
            return Ok(true);
        }
        if self
            .has(by_owner(Kind::EventDeletion).event(event.id))
            .await?
        {
            return Ok(true);
        }
        match event.coordinate() {
            Some(coordinate) => {
                let deletions = by_owner(Kind::EventDeletion).since(event.created_at);
                self.has(deletions.coordinate(&coordinate)).await
            }
            None => Ok(false),
        }
    }

    /// The recipient of the wrap `id` sends it: their subscriptions may ignore it.
    pub fn expect_own_wrap(&self, id: EventId) {
        self.own_wraps.lock().unwrap().insert(id);
    }

    /// Those that were refused after all.
    pub fn forget_own_wraps(&self) {
        self.own_wraps.lock().unwrap().clear();
    }

    async fn delete_named_by(&self, deletion: &Event) -> Result<(), Error> {
        for id in deletion.tags.event_ids() {
            let target = self.events.event_by_id(&id).await?;
            let may_go = |target: &Event| {
                !matches!(target.kind, Kind::EventDeletion | Kind::RequestToVanish)
                    && owner_of(target) == Some(deletion.pubkey)
            };
            if target.as_ref().is_some_and(may_go) {
                self.events.delete(Filter::new().id(id)).await?;
            }
        }
        for coordinate in deletion.tags.coordinates() {
            if coordinate.public_key == deletion.pubkey
                && [INBOX, PUSH_SUBSCRIPTION, APP_DATA[1]].contains(&coordinate.kind)
            {
                let mut versions = Filter::new()
                    .kind(coordinate.kind)
                    .author(deletion.pubkey)
                    .until(deletion.created_at);
                if coordinate.kind.is_addressable() {
                    versions = versions.identifier(coordinate.identifier);
                }
                self.events.delete(versions).await?;
            }
        }
        Ok(())
    }

    async fn vanish(&self, request: &Event) -> Result<(), Error> {
        for theirs in all_of(request.pubkey) {
            self.events.delete(theirs.until(request.created_at)).await?;
        }
        Ok(())
    }
}

impl std::fmt::Debug for InboxStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("InboxStore")
    }
}

type Answer<'a, T> = Pin<Box<dyn Future<Output = Result<T, Error>> + Send + 'a>>;

impl NostrDatabase for InboxStore {
    fn backend(&self) -> &'static str {
        self.events.backend()
    }

    fn features(&self) -> Features {
        self.events.features()
    }

    fn save_event<'a>(&'a self, event: &'a Event) -> Answer<'a, SaveEventStatus> {
        Box::pin(async move {
            let is_own = self.own_wraps.lock().unwrap().remove(&event.id);
            // Before the request is saved: if the server stops in between, the client had no answer and asks again.
            match event.kind {
                Kind::EventDeletion => self.delete_named_by(event).await?,
                Kind::RequestToVanish => self.vanish(event).await?,
                _ => {}
            }
            let status = self.events.save_event(event).await?;
            if status.is_success() && event.kind == Kind::GiftWrap {
                self.messages.add(event);
                self.notifier.announce(event.clone(), is_own);
            } else if status.is_success() && is_data(event) {
                self.data.add(event);
            }
            Ok(status)
        })
    }

    fn check_id<'a>(&'a self, id: &'a EventId) -> Answer<'a, DatabaseEventStatus> {
        self.events.check_id(id)
    }

    fn event_by_id<'a>(&'a self, id: &'a EventId) -> Answer<'a, Option<Event>> {
        self.events.event_by_id(id)
    }

    fn count(&self, filter: Filter) -> Answer<'_, usize> {
        self.events.count(filter)
    }

    fn query(&self, filter: Filter) -> Answer<'_, BTreeSet<Event>> {
        Box::pin(async move {
            // The relay gives calls to those who listen without a word to the store.
            let mut found = match filter.kinds.as_ref() {
                Some(kinds) if kinds.contains(&CALL) => {
                    BTreeSet::from_iter(self.calls.query(&filter, Instant::now()))
                }
                _ => BTreeSet::new(),
            };
            found.extend(self.events.query(filter).await?);
            Ok(found)
        })
    }

    fn negentropy_items(&self, filter: Filter) -> Answer<'_, Vec<(EventId, Timestamp)>> {
        self.events.negentropy_items(filter)
    }

    fn delete(&self, filter: Filter) -> Answer<'_, ()> {
        self.events.delete(filter)
    }

    fn wipe(&self) -> Answer<'_, ()> {
        self.events.wipe()
    }
}
