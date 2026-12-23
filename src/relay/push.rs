//! NIP-9a: gives the messages that arrive to the push servers their recipients chose.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use nostr::prelude::*;
use nostr_database::{DatabaseEventStatus, NostrDatabase};
use nostr_push_server::PushServer;
use nostr_push_server::delivery::Answer;
use nostr_push_server::endpoint::{self, PublicResolver};
use nostr_push_server::limits::network_of;
use reqwest::header::CONTENT_TYPE;
use reqwest::{Client, StatusCode, redirect};
use serde::Serialize;
use serde_json::value::RawValue;
use tokio::sync::Semaphore;

use super::{CALL, FailingHost, PUSH_SUBSCRIPTION};
use crate::metrics::Metrics;

const MAX_CHALLENGES: usize = 100;
const MAX_CHALLENGES_PER_NETWORK: usize = 4;

/// Requests at once for one subscription, for one host, and in all. Once it fails, one at a time.
const MAX_PER_SUBSCRIPTION: usize = 4;
const MAX_PER_HOST: usize = 100;
const MAX_REQUESTS: usize = 1000;

/// Failures in a row that suspend a subscription.
const MAX_FAILURES: u32 = 3;

#[derive(Debug, Clone)]
pub struct Timings {
    pub challenge: Duration,
    pub request: Duration,
    /// A slower answer is a failure.
    pub answer_within: Duration,
    /// The first suspension. Each failure after it doubles the next one.
    pub suspend: Duration,
    pub max_suspend: Duration,
    pub delete_after: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            challenge: Duration::from_secs(5),
            request: Duration::from_secs(10),
            answer_within: Duration::from_secs(5),
            suspend: Duration::from_secs(60),
            max_suspend: Duration::from_secs(3600),
            delete_after: Duration::from_secs(24 * 3600),
        }
    }
}

enum Callback {
    /// The token of a callback of the push server in this program.
    Inside(String),
    Outside(Url),
}

struct Subscription {
    filters: Vec<Filter>,
    ignored: Vec<Filter>,
    callback: Callback,
    include_event: bool,
    ignore_self: bool,
}

impl Subscription {
    fn parse(
        event: &Event,
        push: Option<&PushServer>,
        allow_private: bool,
    ) -> anyhow::Result<Self> {
        let (mut filters, mut ignored, mut callbacks) = (Vec::new(), Vec::new(), Vec::new());
        let (mut include_event, mut ignore_self) = (false, false);
        for tag in event.tags.iter() {
            let filter = || {
                Filter::from_json(tag.content().unwrap_or_default())
                    .with_context(|| format!("the {} tag is not a filter", tag.kind()))
            };
            match tag.kind() {
                "filter" => filters.push(filter()?),
                "ignore" => ignored.push(filter()?),
                "callback" => callbacks.extend(tag.content()),
                "include_event" => include_event = true,
                "ignore_self" => ignore_self = true,
                _ => {}
            }
        }
        let wants_messages = |filter: &Filter| {
            let kinds = filter.kinds.as_ref();
            kinds.is_none_or(|kinds| {
                kinds.is_empty() || kinds.contains(&Kind::GiftWrap) || kinds.contains(&CALL)
            })
        };
        ensure!(
            filters.iter().any(wants_messages),
            "this relay only pushes kinds 1059 and 21059, and no filter asks for them"
        );
        let [callback] = callbacks[..] else {
            bail!("a subscription has one callback");
        };
        let callback = match push.and_then(|push| push.token_of(callback)) {
            Some(token) => Callback::Inside(token.into()),
            None => Callback::Outside(
                endpoint::parse(callback, allow_private).context("the callback cannot be used")?,
            ),
        };
        Ok(Self {
            filters,
            ignored,
            callback,
            include_event,
            ignore_self,
        })
    }

    fn wants(&self, wrap: &Event, is_own: bool) -> bool {
        let matches = |filters: &[Filter]| {
            filters
                .iter()
                .any(|filter| filter.match_event(wrap, MatchEventOptions::new()))
        };
        !(is_own && self.ignore_self) && matches(&self.filters) && !matches(&self.ignored)
    }
}

fn client(allow_private: bool, timeout: Duration) -> anyhow::Result<Client> {
    Ok(Client::builder()
        .user_agent(concat!("iolite-server/", env!("CARGO_PKG_VERSION")))
        .dns_resolver(Arc::new(PublicResolver { allow_private }))
        .redirect(redirect::Policy::none())
        .no_proxy()
        .timeout(timeout)
        .build()?)
}

pub struct Unverified {
    pub reason: String,
    /// The client can try again later.
    pub is_busy: bool,
}

impl From<anyhow::Error> for Unverified {
    fn from(error: anyhow::Error) -> Self {
        Self {
            reason: format!("{error:#}"),
            is_busy: false,
        }
    }
}

/// Makes sure that a subscription can work, and that its callback agrees to be called.
pub struct Verifier {
    push: Option<PushServer>,
    client: Client,
    allow_private: bool,
    running: Mutex<HashMap<IpAddr, usize>>,
}

impl Verifier {
    pub fn new(
        push: Option<PushServer>,
        allow_private: bool,
        timings: Timings,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            push,
            client: client(allow_private, timings.challenge)?,
            allow_private,
            running: Mutex::default(),
        })
    }

    pub async fn check(&self, event: &Event, from: IpAddr) -> Result<(), Unverified> {
        let subscription = Subscription::parse(event, self.push.as_ref(), self.allow_private)?;
        let url = match subscription.callback {
            Callback::Inside(token) => {
                let is_valid = self.push.as_ref().is_some_and(|push| push.is_valid(&token));
                return match is_valid {
                    true => Ok(()),
                    false => Err(
                        anyhow::anyhow!("callback verification failed: unknown callback").into(),
                    ),
                };
            }
            Callback::Outside(url) => url,
        };
        let _turn = self.turn(from).ok_or_else(|| Unverified {
            reason: "too many push subscriptions at once, try again later".into(),
            is_busy: true,
        })?;
        Ok(self
            .challenge(url)
            .await
            .context("callback verification failed")?)
    }

    async fn challenge(&self, mut url: Url) -> anyhow::Result<()> {
        let mut random = [0; 32];
        getrandom::fill(&mut random)?;
        let challenge = random.map(|byte| format!("{byte:02x}")).concat();
        url.query_pairs_mut().append_pair("challenge", &challenge);

        // Without the error itself, which would show the address the name resolved to.
        let mut answer = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("no answer"))?;
        ensure!(
            answer.status().is_success(),
            "answered {}",
            answer.status().as_u16()
        );
        let mut body = Vec::new();
        while let Some(chunk) = answer
            .chunk()
            .await
            .map_err(|_| anyhow::anyhow!("no answer"))?
        {
            body.extend_from_slice(&chunk);
            if body.len() > challenge.len() {
                break;
            }
        }
        ensure!(
            body == challenge.as_bytes(),
            "the response is not the challenge"
        );
        Ok(())
    }

    fn turn(&self, from: IpAddr) -> Option<Turn<'_>> {
        let network = network_of(from);
        let mut running = self.running.lock().unwrap();
        let here = running.get(&network).copied().unwrap_or_default();
        if here >= MAX_CHALLENGES_PER_NETWORK || running.values().sum::<usize>() >= MAX_CHALLENGES {
            return None;
        }
        running.insert(network, here + 1);
        Some(Turn {
            verifier: self,
            network,
        })
    }
}

/// Given back even when the client leaves before the end.
struct Turn<'a> {
    verifier: &'a Verifier,
    network: IpAddr,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut running = self.verifier.running.lock().unwrap();
        if let Some(here) = running.get_mut(&self.network) {
            *here -= 1;
            if *here == 0 {
                running.remove(&self.network);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Sent,
    Gone,
    Failed,
}

#[derive(Default)]
struct Health {
    running: usize,
    failures: u32,
    failing_since: Option<Instant>,
    suspended_until: Option<Instant>,
}

#[derive(Default)]
struct Host {
    running: usize,
    failures: u32,
}

/// How the callbacks behave, by subscription and by host. In memory: a restart gives them all another chance.
#[derive(Default)]
struct Callbacks {
    subscriptions: HashMap<EventId, Health>,
    hosts: HashMap<String, Host>,
}

impl Callbacks {
    fn begin(&mut self, id: EventId, host: &str, now: Instant) -> bool {
        let health = self.subscriptions.entry(id).or_default();
        let on_host = self.hosts.entry(host.into()).or_default();
        let max = if health.failures > 0 {
            1
        } else {
            MAX_PER_SUBSCRIPTION
        };
        let max_on_host = if on_host.failures >= MAX_FAILURES {
            1
        } else {
            MAX_PER_HOST
        };
        let is_suspended = health.suspended_until.is_some_and(|until| now < until);
        if is_suspended || health.running >= max || on_host.running >= max_on_host {
            return false;
        }
        health.running += 1;
        on_host.running += 1;
        true
    }

    /// Whether the subscription has to go.
    fn end(
        &mut self,
        id: EventId,
        host: &str,
        outcome: Outcome,
        now: Instant,
        timings: &Timings,
    ) -> bool {
        if let Some(on_host) = self.hosts.get_mut(host) {
            on_host.running -= 1;
            on_host.failures = match outcome {
                Outcome::Failed => on_host.failures + 1,
                _ => 0,
            };
            if on_host.running == 0 && on_host.failures == 0 {
                self.hosts.remove(host);
            }
        }
        let Some(health) = self.subscriptions.get_mut(&id) else {
            return false;
        };
        health.running -= 1;
        match outcome {
            Outcome::Sent => {
                *health = Health {
                    running: health.running,
                    ..Health::default()
                };
                if health.running == 0 {
                    self.subscriptions.remove(&id);
                }
                false
            }
            Outcome::Gone => true,
            Outcome::Failed => {
                health.failures += 1;
                let since = *health.failing_since.get_or_insert(now);
                if let Some(times) = health.failures.checked_sub(MAX_FAILURES) {
                    let pause = timings.suspend.saturating_mul(1 << times.min(16));
                    health.suspended_until = Some(now + pause.min(timings.max_suspend));
                }
                now.duration_since(since) >= timings.delete_after
            }
        }
    }
}

pub struct Notifier {
    events: Arc<dyn NostrDatabase>,
    /// As NIP-9a wants it: normalized, with its last slash.
    relay: String,
    push: Option<PushServer>,
    client: Client,
    allow_private: bool,
    timings: Timings,
    requests: Semaphore,
    callbacks: Mutex<Callbacks>,
    metrics: Arc<Metrics>,
}

#[derive(Serialize)]
struct Notification<'a> {
    id: &'a str,
    relay: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    event: Option<&'a RawValue>,
}

impl Notifier {
    pub fn new(
        events: Arc<dyn NostrDatabase>,
        url: RelayUrl,
        push: Option<PushServer>,
        allow_private: bool,
        timings: Timings,
        metrics: Arc<Metrics>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            events,
            relay: format!("{}/", url.as_str_without_trailing_slash()),
            push,
            client: client(allow_private, timings.request)?,
            allow_private,
            timings,
            requests: Semaphore::new(MAX_REQUESTS),
            callbacks: Mutex::default(),
            metrics,
        })
    }

    pub fn failing(&self) -> Vec<FailingHost> {
        let callbacks = self.callbacks.lock().unwrap();
        let failing = callbacks.hosts.iter().filter(|(_, host)| host.failures > 0);
        let mut failing: Vec<_> = failing
            .map(|(name, host)| FailingHost {
                host: name.clone(),
                failures: host.failures,
            })
            .collect();
        failing.sort_by(|a, b| (b.failures, &a.host).cmp(&(a.failures, &b.host)));
        failing
    }

    /// Tells the devices of its recipient that `wrap` is here. `is_own` when the recipient sent it.
    pub fn announce(self: &Arc<Self>, wrap: Event, is_own: bool) {
        let notifier = self.clone();
        tokio::spawn(async move {
            if let Err(e) = notifier.find_devices(wrap, is_own).await {
                tracing::error!("cannot read the push subscriptions: {e}");
            }
        });
    }

    async fn find_devices(self: Arc<Self>, wrap: Event, is_own: bool) -> anyhow::Result<()> {
        let Some(recipient) = super::store::owner_of(&wrap) else {
            return Ok(());
        };
        let theirs = Filter::new().kind(PUSH_SUBSCRIPTION).author(recipient);
        let wrap = Arc::new(wrap);
        for event in self.events.query(theirs).await? {
            let push = self.push.as_ref();
            let Ok(subscription) = Subscription::parse(&event, push, self.allow_private) else {
                continue;
            };
            if !event.is_expired() && subscription.wants(&wrap, is_own) {
                tokio::spawn(self.clone().notify(event.id, subscription, wrap.clone()));
            }
        }
        Ok(())
    }

    async fn notify(self: Arc<Self>, id: EventId, subscription: Subscription, wrap: Arc<Event>) {
        let event = subscription
            .include_event
            .then(|| RawValue::from_string(wrap.as_json()));
        let event = event.and_then(Result::ok);
        let is_gone = match subscription.callback {
            Callback::Inside(token) => {
                // It keeps count of what a device gets, and tells it when some is held back.
                let Some(push) = &self.push else { return };
                let answer = push
                    .notify(&token, wrap.id.to_hex(), self.relay.clone(), event)
                    .await;
                let counter = match answer {
                    Answer::Sent | Answer::Later => &self.metrics.callbacks_sent,
                    Answer::Gone => &self.metrics.callbacks_gone,
                    Answer::Overloaded => &self.metrics.callbacks_failed,
                };
                counter.add();
                answer == Answer::Gone
            }
            Callback::Outside(url) => self.call(id, url, &wrap.id.to_hex(), event).await,
        };
        if is_gone && let Err(e) = self.events.delete(Filter::new().id(id)).await {
            tracing::error!("cannot delete a push subscription: {e}");
        }
    }

    /// Whether the subscription has to go.
    async fn call(&self, id: EventId, url: Url, wrap: &str, event: Option<Box<RawValue>>) -> bool {
        // The path is left out of the log: it is enough to send messages to a device.
        let host = url.host_str().unwrap_or_default().to_string();
        let turn = self.requests.try_acquire();
        if turn.is_err()
            || !self
                .callbacks
                .lock()
                .unwrap()
                .begin(id, &host, Instant::now())
        {
            self.metrics.callbacks_skipped.add();
            return false;
        }
        let notification = Notification {
            id: wrap,
            relay: &self.relay,
            event: event.as_deref(),
        };
        let body = serde_json::to_vec(&notification).expect("strings always encode");
        let outcome = self.post(url, body, &host).await;
        match outcome {
            Outcome::Sent => self.metrics.callbacks_sent.add(),
            Outcome::Gone => self.metrics.callbacks_gone.add(),
            Outcome::Failed => self.metrics.callbacks_failed.add(),
        }
        let mut callbacks = self.callbacks.lock().unwrap();
        callbacks.end(id, &host, outcome, Instant::now(), &self.timings)
    }

    async fn post(&self, url: Url, body: Vec<u8>, host: &str) -> Outcome {
        let start = Instant::now();
        let request = self
            .client
            .post(url)
            .header(CONTENT_TYPE, "application/json")
            .body(body);
        match request.send().await {
            Ok(answer) if answer.status() == StatusCode::NOT_FOUND => Outcome::Gone,
            Ok(answer) if answer.status().is_success() => {
                if start.elapsed() <= self.timings.answer_within {
                    return Outcome::Sent;
                }
                tracing::warn!("the push server at {host} is slow");
                Outcome::Failed
            }
            Ok(answer) => {
                tracing::warn!(
                    "the push server at {host} answered {}",
                    answer.status().as_u16()
                );
                Outcome::Failed
            }
            Err(_) => {
                tracing::warn!("the push server at {host} did not answer");
                Outcome::Failed
            }
        }
    }

    pub async fn forget_deleted(&self) {
        let known: Vec<EventId> = {
            let callbacks = self.callbacks.lock().unwrap();
            callbacks.subscriptions.keys().copied().collect()
        };
        for id in known {
            if self.events.check_id(&id).await.ok() == Some(DatabaseEventStatus::NotExistent) {
                let mut callbacks = self.callbacks.lock().unwrap();
                if callbacks
                    .subscriptions
                    .get(&id)
                    .is_some_and(|health| health.running == 0)
                {
                    callbacks.subscriptions.remove(&id);
                }
            }
        }
        let mut callbacks = self.callbacks.lock().unwrap();
        if callbacks.subscriptions.is_empty() {
            callbacks.hosts.retain(|_, host| host.running > 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    #[test]
    fn suspends_a_callback_that_fails_then_drops_it() {
        let (mut callbacks, timings) = (Callbacks::default(), Timings::default());
        let (id, start) = (EventId::from_byte_array([0; 32]), Instant::now());
        for _ in 0..MAX_PER_SUBSCRIPTION {
            assert!(callbacks.begin(id, "push.example", start));
        }
        assert!(!callbacks.begin(id, "push.example", start));
        for _ in 0..MAX_PER_SUBSCRIPTION {
            assert!(!callbacks.end(id, "push.example", Outcome::Failed, start, &timings));
        }

        // 4 failures: 2 minutes
        assert!(!callbacks.begin(id, "push.example", start + timings.suspend));
        let mut now = start + timings.suspend * 2;
        assert!(callbacks.begin(id, "push.example", now));
        assert!(
            !callbacks.begin(id, "push.example", now),
            "one at a time once it failed"
        );
        while !callbacks.end(id, "push.example", Outcome::Failed, now, &timings) {
            now += HOUR;
            assert!(
                callbacks.begin(id, "push.example", now),
                "never more than an hour"
            );
        }
        assert!((23 * HOUR..=25 * HOUR).contains(&(now - start)));
    }

    #[test]
    fn a_callback_that_works_again_starts_over() {
        let (mut callbacks, timings) = (Callbacks::default(), Timings::default());
        let (id, now) = (EventId::from_byte_array([0; 32]), Instant::now());
        for outcome in [Outcome::Failed, Outcome::Failed, Outcome::Sent] {
            assert!(callbacks.begin(id, "push.example", now));
            assert!(!callbacks.end(id, "push.example", outcome, now, &timings));
        }
        assert!(callbacks.subscriptions.is_empty() && callbacks.hosts.is_empty());
    }
}
