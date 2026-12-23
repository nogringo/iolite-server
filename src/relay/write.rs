use std::borrow::Cow;
use std::cmp::Reverse;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nostr::prelude::*;
use nostr_database::DatabaseEventStatus;
use nostr_database::error::Error;
use nostr_push_server::limits::{AddressLimiter, network_of};
use nostr_sdk::local_relay::{WritePolicy, WritePolicyResult};

use super::push::Verifier;
use super::store::{InboxStore, all_of, names_data, size_on_disk};
use super::{APP_DATA, CALL, PUSH_SUBSCRIPTION};
use crate::blocks::Blocks;
use crate::limits::Quota;
use crate::metrics::Metrics;

/// How far ahead of the server the clock of a client may be.
const MAX_AHEAD: Duration = Duration::from_secs(15 * 60);

/// How old the wrap of a call may be. It means nothing later, and others refuse it too.
const CALL_LASTS: Duration = Duration::from_secs(60);

/// What the relay takes. Everyone may send, for the recipients who have an inbox here, and keep the data of
/// their apps.
pub struct WriteRules {
    pub store: Arc<InboxStore>,
    pub verifier: Verifier,
    pub blocks: Arc<Blocks>,
    pub events: AddressLimiter,
    pub sent: Quota<IpAddr>,
    pub received: Quota<PublicKey>,
    pub data_sent: Quota<IpAddr>,
    pub max_storage: u64,
    pub max_data_storage: u64,
    pub retention: Duration,
    pub subscriptions_per_pubkey: usize,
    pub metrics: Arc<Metrics>,
}

impl std::fmt::Debug for WriteRules {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WriteRules")
    }
}

enum Refusal {
    /// There is nothing to do, and the client has what it wants.
    Duplicate(&'static str),
    Blocked(Cow<'static, str>),
    Invalid(Cow<'static, str>),
    RateLimited(Cow<'static, str>),
    Full,
    Store(Error),
}

impl From<Error> for Refusal {
    fn from(error: Error) -> Self {
        Self::Store(error)
    }
}

const SLOW_DOWN: Refusal = Refusal::RateLimited(Cow::Borrowed("slow down"));
const ALREADY_HERE: Refusal = Refusal::Duplicate("already have this event");

fn blocked(reason: &'static str) -> Refusal {
    Refusal::Blocked(reason.into())
}

fn invalid(reason: impl Into<Cow<'static, str>>) -> Refusal {
    Refusal::Invalid(reason.into())
}

impl WriteRules {
    /// `from` is none for what another service of this program sends: it counts addresses itself.
    async fn check(
        &self,
        event: &Event,
        from: Option<IpAddr>,
        reader: Option<&PublicKey>,
    ) -> Result<(), Refusal> {
        if let Some(ip) = from {
            if self.blocks.has_address(ip) {
                return Err(blocked("not welcome here"));
            }
            if !self.events.allow(ip, Instant::now()) {
                return Err(SLOW_DOWN);
            }
        }
        if self.store.events.check_id(&event.id).await? == DatabaseEventStatus::Saved {
            return Err(ALREADY_HERE);
        }
        let now = Timestamp::now();
        if event.created_at > now + MAX_AHEAD {
            return Err(invalid("dated in the future"));
        }
        match event.kind {
            Kind::GiftWrap => self.check_wrap(event, now, from, reader).await,
            kind if kind == CALL => self.check_call(event, now, from, reader).await,
            Kind::InboxRelays => self.check_inbox(event).await,
            Kind::EventDeletion => self.check_deletion(event, from).await,
            Kind::RequestToVanish => self.check_vanish(event).await,
            kind if kind == PUSH_SUBSCRIPTION => self.check_subscription(event, from).await,
            kind if APP_DATA.contains(&kind) => self.check_data(event, from).await,
            _ => Err(blocked(
                "this relay only takes private messages and the data of apps",
            )),
        }
    }

    async fn check_wrap(
        &self,
        wrap: &Event,
        now: Timestamp,
        from: Option<IpAddr>,
        reader: Option<&PublicKey>,
    ) -> Result<(), Refusal> {
        let mut recipients = wrap.tags.public_keys();
        let (Some(recipient), None) = (recipients.next(), recipients.next()) else {
            return Err(invalid("a gift wrap has one recipient"));
        };
        if wrap.created_at + self.retention <= now {
            let days = self.retention.as_secs() / 86400;
            return Err(invalid(format!(
                "too old, this relay keeps messages for {days} days"
            )));
        }
        if self.blocks.has_pubkey(&recipient) || !self.store.has_inbox(recipient).await? {
            return Err(blocked("the recipient has no inbox here"));
        }
        // Maybe a new message: wraps are dated up to two days back. Its sender must know that it is not here.
        if self
            .store
            .vanished_after(recipient, wrap.created_at)
            .await?
        {
            return Err(blocked("the recipient deleted everything up to that date"));
        }
        // Answered as one that is still there: the sender must not learn that it was deleted.
        if self.store.is_deleted(wrap).await? {
            return Err(ALREADY_HERE);
        }
        self.check_room(wrap, recipient, from)?;
        if reader == Some(&recipient) {
            self.store.expect_own_wrap(wrap.id);
        }
        Ok(())
    }

    /// It never reaches the store, which has the last word on the others: it is kept from here.
    async fn check_call(
        &self,
        wrap: &Event,
        now: Timestamp,
        from: Option<IpAddr>,
        reader: Option<&PublicKey>,
    ) -> Result<(), Refusal> {
        let mut recipients = wrap.tags.public_keys();
        let (Some(recipient), None) = (recipients.next(), recipients.next()) else {
            return Err(invalid("a gift wrap has one recipient"));
        };
        let Some(ip) = from else {
            return Err(blocked("a call cannot wait"));
        };
        if wrap.created_at + CALL_LASTS <= now {
            return Err(invalid("too old for a call"));
        }
        if self.blocks.has_pubkey(&recipient) || !self.store.has_inbox(recipient).await? {
            return Err(blocked("the recipient has no inbox here"));
        }
        if self.store.calls.has(&wrap.id) {
            return Err(ALREADY_HERE);
        }
        let (network, size) = (network_of(ip), size_on_disk(wrap));
        if !self.sent.take(network, size, Instant::now()) {
            return Err(SLOW_DOWN);
        }
        if !self.received.take(recipient, size, Instant::now()) {
            self.sent.give_back(&network, size);
            return Err(SLOW_DOWN);
        }
        match self.store.keep_call(wrap, reader == Some(&recipient)) {
            true => Ok(()),
            false => Err(Refusal::Full),
        }
    }

    fn check_room(
        &self,
        wrap: &Event,
        recipient: PublicKey,
        from: Option<IpAddr>,
    ) -> Result<(), Refusal> {
        let (size, now) = (size_on_disk(wrap), Instant::now());
        if self.store.messages.total().bytes + size > self.max_storage {
            return Err(Refusal::Full);
        }
        let network = from.map(network_of);
        if network.is_some_and(|network| !self.sent.take(network, size, now)) {
            return Err(SLOW_DOWN);
        }
        if !self.received.take(recipient, size, now) {
            if let Some(network) = network {
                self.sent.give_back(&network, size);
            }
            return Err(SLOW_DOWN);
        }
        Ok(())
    }

    /// Its author has no inbox here, and nothing tells whose it is: iolite signs it with a key of its own.
    async fn check_data(&self, data: &Event, from: Option<IpAddr>) -> Result<(), Refusal> {
        if self.blocks.has_pubkey(&data.pubkey) {
            return Err(blocked("not welcome here"));
        }
        // Another device of its author did not hear of it yet, and has nothing to do about it.
        if self.store.is_deleted(data).await? {
            return Err(Refusal::Duplicate("it was deleted"));
        }
        if data.kind.is_addressable()
            && (self.current_version(data).await?).is_some_and(|current| replaces(&current, data))
        {
            return Err(Refusal::Duplicate("a newer version is already here"));
        }
        self.check_data_room(data)?;
        self.take_data_quota(data, from)
    }

    fn check_data_room(&self, data: &Event) -> Result<(), Refusal> {
        match self.store.data.total().bytes + size_on_disk(data) > self.max_data_storage {
            true => Err(Refusal::Full),
            false => Ok(()),
        }
    }

    fn take_data_quota(&self, data: &Event, from: Option<IpAddr>) -> Result<(), Refusal> {
        let (network, size) = (from.map(network_of), size_on_disk(data));
        match network.is_none_or(|network| self.data_sent.take(network, size, Instant::now())) {
            true => Ok(()),
            false => Err(SLOW_DOWN),
        }
    }

    async fn check_inbox(&self, list: &Event) -> Result<(), Refusal> {
        if self.blocks.has_pubkey(&list.pubkey) {
            return Err(blocked("not welcome here"));
        }
        let current = self.check_version(list).await?;
        let was_named = current.is_some_and(|current| self.store.is_named_by(&current));
        if !was_named && !self.store.is_named_by(list) {
            return Err(blocked("this list does not name this relay"));
        }
        Ok(())
    }

    async fn check_subscription(
        &self,
        subscription: &Event,
        from: Option<IpAddr>,
    ) -> Result<(), Refusal> {
        if self.blocks.has_pubkey(&subscription.pubkey)
            || !self.store.has_inbox(subscription.pubkey).await?
        {
            return Err(blocked("you have no inbox here"));
        }
        if !self.store.is_named_by(subscription) {
            return Err(invalid("the subscription does not name this relay"));
        }
        if self.check_version(subscription).await?.is_none() {
            let all = Filter::new()
                .kind(PUSH_SUBSCRIPTION)
                .author(subscription.pubkey);
            let max = self.subscriptions_per_pubkey;
            if self.store.events.count(all).await? >= max {
                let reason = format!("at most {max} push subscriptions, delete one first");
                return Err(Refusal::Blocked(reason.into()));
            }
        }
        self.verifier
            .check(subscription, from.unwrap_or(Ipv4Addr::LOCALHOST.into()))
            .await
            .map_err(|e| match e.is_busy {
                true => Refusal::RateLimited(e.reason.into()),
                false => invalid(e.reason),
            })
    }

    /// The version `event` replaces. Refuses one that was replaced or deleted.
    async fn check_version(&self, event: &Event) -> Result<Option<Event>, Refusal> {
        if self.store.is_deleted(event).await? {
            return Err(blocked("it was deleted"));
        }
        let current = self.current_version(event).await?;
        if (current.as_ref()).is_some_and(|current| replaces(current, event)) {
            return Err(blocked("a newer version is already here"));
        }
        Ok(current)
    }

    async fn current_version(&self, event: &Event) -> Result<Option<Event>, Refusal> {
        let mut versions = Filter::new().kind(event.kind).author(event.pubkey);
        if event.kind.is_addressable() {
            versions = versions.identifier(event.tags.identifier().unwrap_or_default());
        }
        Ok(self.store.latest(versions).await?)
    }

    async fn check_deletion(&self, deletion: &Event, from: Option<IpAddr>) -> Result<(), Refusal> {
        let names_some = deletion.tags.event_ids().next().is_some()
            || deletion.tags.coordinates().next().is_some();
        if !names_some {
            return Err(invalid("the deletion names nothing"));
        }
        let author = deletion.pubkey;
        let wraps = Filter::new().kind(Kind::GiftWrap).pubkey(author);
        let data = Filter::new().kinds(APP_DATA).author(author);
        let has_data = self.store.has(data).await?;
        if !has_data && !self.store.has_inbox(author).await? && !self.store.has(wraps).await? {
            // It may come before the data it names, and keeps it away.
            if !names_data(deletion) || self.blocks.has_pubkey(&author) {
                return Err(blocked("you have no inbox here"));
            }
            self.check_data_room(deletion)?;
        }
        if self.store.is_deleted(deletion).await? {
            return Err(ALREADY_HERE);
        }
        // It stays as the data does. A full relay takes it all the same: it makes room.
        match has_data || names_data(deletion) {
            true => self.take_data_quota(deletion, from),
            false => Ok(()),
        }
    }

    async fn check_vanish(&self, request: &Event) -> Result<(), Refusal> {
        if !self.store.is_vanish_request(request) {
            return Err(invalid("the request does not name this relay"));
        }
        // Kept only when it deletes something, or anyone could fill the store with them.
        let [own, received] = all_of(request.pubkey);
        if !self.store.has(own).await? && !self.store.has(received).await? {
            return Err(Refusal::Duplicate("nothing of yours is here"));
        }
        if self.store.is_deleted(request).await? {
            return Err(ALREADY_HERE);
        }
        Ok(())
    }
}

/// Whether `current` takes the place of `other`, another version of the same event.
fn replaces(current: &Event, other: &Event) -> bool {
    (current.created_at, Reverse(current.id)) > (other.created_at, Reverse(other.id))
}

impl WriteRules {
    pub async fn admit(
        &self,
        event: &Event,
        from: Option<IpAddr>,
        reader: Option<&PublicKey>,
    ) -> WritePolicyResult {
        let Err(refusal) = self.check(event, from, reader).await else {
            self.metrics.accepted.add();
            return WritePolicyResult::Accept;
        };
        if let Refusal::Duplicate(message) = refusal {
            return WritePolicyResult::ok_msg(MachineReadablePrefix::Duplicate, message);
        }
        self.metrics.refused.add();
        let (prefix, message) = match refusal {
            Refusal::Blocked(reason) => (MachineReadablePrefix::Blocked, reason),
            Refusal::Invalid(reason) => (MachineReadablePrefix::Invalid, reason),
            Refusal::RateLimited(reason) => (MachineReadablePrefix::RateLimited, reason),
            Refusal::Duplicate(reason) => (MachineReadablePrefix::Duplicate, reason.into()),
            Refusal::Full => {
                let what = match event.kind {
                    kind if kind == Kind::GiftWrap || kind == CALL => "messages",
                    _ => "the data of apps",
                };
                tracing::error!("the relay is full, and refuses {what}");
                let reason = "this relay is full, try again later";
                (MachineReadablePrefix::Error, reason.into())
            }
            Refusal::Store(e) => {
                tracing::error!("cannot check an event: {e}");
                (MachineReadablePrefix::Error, "internal error".into())
            }
        };
        WritePolicyResult::reject(prefix, message)
    }
}

/// The rules, for what comes over a connection.
#[derive(Debug)]
pub struct ClientRules(pub Arc<WriteRules>);

impl WritePolicy for ClientRules {
    fn admit_event<'a>(
        &'a self,
        event: &'a Event,
        addr: &'a SocketAddr,
        public_key: Option<&'a PublicKey>,
    ) -> Pin<Box<dyn Future<Output = WritePolicyResult> + Send + 'a>> {
        Box::pin(self.0.admit(event, Some(addr.ip()), public_key))
    }
}
