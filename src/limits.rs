use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const DAY: Duration = Duration::from_secs(24 * 3600);

/// Past this many senders, those with nothing left to count are forgotten.
const MAX_TRACKED: usize = 10_000;

struct Usage {
    bytes: f64,
    at: Instant,
}

/// The bytes each one may send in a day, given back little by little. In memory only.
pub struct Quota<K> {
    per_day: u64,
    usages: Mutex<HashMap<K, Usage>>,
}

impl<K: Eq + Hash> Quota<K> {
    pub fn new(per_day: u64) -> Self {
        Self {
            per_day,
            usages: Mutex::default(),
        }
    }

    fn left_of(&self, usage: &Usage, now: Instant) -> f64 {
        let elapsed = now.saturating_duration_since(usage.at).as_secs_f64() / DAY.as_secs_f64();
        (usage.bytes - elapsed * self.per_day as f64).max(0.0)
    }

    pub fn has_room(&self, who: &K, bytes: u64, now: Instant) -> bool {
        let usages = self.usages.lock().unwrap();
        let used = usages.get(who).map_or(0.0, |u| self.left_of(u, now));
        used + bytes as f64 <= self.per_day as f64
    }

    pub fn take(&self, who: K, bytes: u64, now: Instant) -> bool {
        let mut usages = self.usages.lock().unwrap();
        if usages.len() >= MAX_TRACKED {
            usages.retain(|_, usage| self.left_of(usage, now) > 0.0);
        }
        let used = usages.get(&who).map_or(0.0, |u| self.left_of(u, now)) + bytes as f64;
        let allowed = used <= self.per_day as f64;
        if allowed {
            usages.insert(
                who,
                Usage {
                    bytes: used,
                    at: now,
                },
            );
        }
        allowed
    }

    /// What was taken and not kept in the end.
    pub fn give_back(&self, who: &K, bytes: u64) {
        if let Some(usage) = self.usages.lock().unwrap().get_mut(who) {
            usage.bytes = (usage.bytes - bytes as f64).max(0.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gives_a_day_of_bytes_back_over_a_day() {
        let (quota, start) = (Quota::new(1000), Instant::now());
        assert!(quota.take("a", 600, start));
        assert!(!quota.take("a", 600, start));
        assert!(quota.take("a", 400, start));
        assert!(quota.take("b", 1000, start), "each one has its own");
        assert!(!quota.take("a", 500, start + DAY / 4));
        assert!(quota.has_room(&"a", 500, start + DAY / 2));
        assert!(quota.take("a", 500, start + DAY / 2));
        quota.give_back(&"a", 500);
        assert!(quota.take("a", 500, start + DAY / 2));
        assert!(
            !quota.take("c", 1001, start),
            "never more than a day at once"
        );
    }
}
