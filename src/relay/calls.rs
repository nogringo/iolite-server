use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use nostr::prelude::*;

/// How long a wrap stays for a phone that a push wakes. A caller gives up after a minute.
const KEPT: Duration = Duration::from_secs(60);

/// What all of them may take in memory.
const MAX_BYTES: usize = 32 << 20;

/// The wraps of calls that just came (NIP-AC). They never reach the disk.
#[derive(Default)]
pub struct Calls {
    recent: Mutex<Recent>,
}

#[derive(Default)]
struct Recent {
    /// The oldest first.
    wraps: VecDeque<(Instant, usize, Event)>,
    bytes: usize,
}

impl Recent {
    fn forget_old(&mut self, now: Instant) {
        while let Some((at, size, _)) = self.wraps.front()
            && now.saturating_duration_since(*at) >= KEPT
        {
            self.bytes -= size;
            self.wraps.pop_front();
        }
    }
}

impl Calls {
    /// False when there is no room.
    pub fn keep(&self, wrap: &Event, now: Instant) -> bool {
        let mut recent = self.recent.lock().unwrap();
        recent.forget_old(now);
        let size = wrap.as_json().len();
        if recent.bytes + size > MAX_BYTES {
            return false;
        }
        recent.bytes += size;
        recent.wraps.push_back((now, size, wrap.clone()));
        true
    }

    pub fn has(&self, id: &EventId) -> bool {
        let recent = self.recent.lock().unwrap();
        recent.wraps.iter().any(|(_, _, wrap)| wrap.id == *id)
    }

    /// Those `filter` asks for, the newest first.
    pub fn query(&self, filter: &Filter, now: Instant) -> Vec<Event> {
        let mut recent = self.recent.lock().unwrap();
        recent.forget_old(now);
        (recent.wraps.iter().rev())
            .map(|(_, _, wrap)| wrap)
            .filter(|wrap| filter.match_event(wrap, MatchEventOptions::new()))
            .take(filter.limit.unwrap_or(usize::MAX))
            .cloned()
            .collect()
    }

    pub fn forget_old(&self) {
        self.recent.lock().unwrap().forget_old(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::CALL;

    fn wrap(size: usize) -> Event {
        EventBuilder::new(CALL, "x".repeat(size))
            .finalize(&Keys::generate())
            .unwrap()
    }

    #[test]
    fn keeps_a_wrap_for_a_minute() {
        let (calls, start) = (Calls::default(), Instant::now());
        let (first, second) = (wrap(10), wrap(10));
        assert!(calls.keep(&first, start));
        assert!(calls.keep(&second, start + KEPT / 2));
        let all = Filter::new().kind(CALL);
        assert_eq!(calls.query(&all, start + KEPT / 2).len(), 2);
        assert_eq!(calls.query(&all, start + KEPT), vec![second]);
        assert!(!calls.has(&first.id));
        assert!(calls.query(&all, start + KEPT * 2).is_empty());
        assert_eq!(calls.recent.lock().unwrap().bytes, 0);
    }

    #[test]
    fn takes_no_more_than_its_room() {
        let (calls, now) = (Calls::default(), Instant::now());
        let large = wrap(MAX_BYTES / 2);
        assert!(calls.keep(&large, now));
        assert!(!calls.keep(&large, now));
        assert!(calls.keep(&large, now + KEPT));
    }
}
