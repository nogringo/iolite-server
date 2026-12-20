use std::borrow::Cow;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nostr::prelude::*;
use nostr_database::DatabaseEventStatus;
use nostr_database::error::Error;
use nostr_push_server::limits::AddressLimiter;
use nostr_sdk::local_relay::{WritePolicy, WritePolicyResult};

use super::PUSH_SUBSCRIPTION;
use super::push::Verifier;
use super::store::{InboxStore, all_of};
use crate::metrics::Metrics;

/// How far ahead of the server the clock of a client may be.
const MAX_AHEAD: Duration = Duration::from_secs(15 * 60);

/// What the relay takes. Everyone may send, for the recipients who have an inbox here.
pub struct WriteRules {
    pub store: Arc<InboxStore>,
    pub verifier: Verifier,
    pub events: AddressLimiter,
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
    Store(Error),
}

impl From<Error> for Refusal {
    fn from(error: Error) -> Self {
        Self::Store(error)
    }
}

const ALREADY_HERE: Refusal = Refusal::Duplicate("already have this event");

fn blocked(reason: &'static str) -> Refusal {
    Refusal::Blocked(reason.into())
}

fn invalid(reason: impl Into<Cow<'static, str>>) -> Refusal {
    Refusal::Invalid(reason.into())
}

impl WriteRules {
    async fn check(
        &self,
        event: &Event,
        addr: &SocketAddr,
        reader: Option<&PublicKey>,
    ) -> Result<(), Refusal> {
        if !self.events.allow(addr.ip(), Instant::now()) {
            return Err(Refusal::RateLimited("slow down".into()));
        }
        if self.store.events.check_id(&event.id).await? == DatabaseEventStatus::Saved {
            return Err(ALREADY_HERE);
        }
        let now = Timestamp::now();
        if event.created_at > now + MAX_AHEAD {
            return Err(invalid("dated in the future"));
        }
        match event.kind {
            Kind::GiftWrap => self.check_wrap(event, now, reader).await,
            Kind::InboxRelays => self.check_inbox(event).await,
            Kind::EventDeletion => self.check_deletion(event).await,
            Kind::RequestToVanish => self.check_vanish(event).await,
            kind if kind == PUSH_SUBSCRIPTION => self.check_subscription(event, addr).await,
            _ => Err(blocked("this relay only takes private messages")),
        }
    }

    async fn check_wrap(
        &self,
        wrap: &Event,
        now: Timestamp,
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
        if !self.store.has_inbox(recipient).await? {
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
        if reader == Some(&recipient) {
            self.store.expect_own_wrap(wrap.id);
        }
        Ok(())
    }

    async fn check_inbox(&self, list: &Event) -> Result<(), Refusal> {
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
        addr: &SocketAddr,
    ) -> Result<(), Refusal> {
        if !self.store.has_inbox(subscription.pubkey).await? {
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
            .check(subscription, addr.ip())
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
        let mut versions = Filter::new().kind(event.kind).author(event.pubkey);
        if event.kind.is_addressable() {
            versions = versions.identifier(event.tags.identifier().unwrap_or_default());
        }
        let current = self.store.latest(versions).await?;
        let is_replaced = |current: &Event| {
            (current.created_at, std::cmp::Reverse(current.id))
                > (event.created_at, std::cmp::Reverse(event.id))
        };
        if current.as_ref().is_some_and(is_replaced) {
            return Err(blocked("a newer version is already here"));
        }
        Ok(current)
    }

    async fn check_deletion(&self, deletion: &Event) -> Result<(), Refusal> {
        let names_some = deletion.tags.event_ids().next().is_some()
            || deletion.tags.coordinates().next().is_some();
        if !names_some {
            return Err(invalid("the deletion names nothing"));
        }
        let wraps = Filter::new().kind(Kind::GiftWrap).pubkey(deletion.pubkey);
        if !self.store.has_inbox(deletion.pubkey).await? && !self.store.has(wraps).await? {
            return Err(blocked("you have no inbox here"));
        }
        if self.store.is_deleted(deletion).await? {
            return Err(ALREADY_HERE);
        }
        Ok(())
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

impl WritePolicy for WriteRules {
    fn admit_event<'a>(
        &'a self,
        event: &'a Event,
        addr: &'a SocketAddr,
        public_key: Option<&'a PublicKey>,
    ) -> Pin<Box<dyn Future<Output = WritePolicyResult> + Send + 'a>> {
        Box::pin(async move {
            let Err(refusal) = self.check(event, addr, public_key).await else {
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
                Refusal::Store(e) => {
                    tracing::error!("cannot check an event: {e}");
                    (MachineReadablePrefix::Error, "internal error".into())
                }
            };
            WritePolicyResult::reject(prefix, message)
        })
    }
}
