use std::fmt::Write;

use nostr_push_server::metrics::Counter;

/// Counts for the whole server: nothing here tells one user from another.
#[derive(Default)]
pub struct Metrics {
    pub accepted: Counter,
    pub refused: Counter,
    pub callbacks_sent: Counter,
    pub callbacks_failed: Counter,
    pub callbacks_gone: Counter,
    pub callbacks_skipped: Counter,
}

impl Metrics {
    pub fn render(&self) -> String {
        let counters = [
            ("accepted_total", "Events the relay took.", &self.accepted),
            ("refused_total", "Events the relay refused.", &self.refused),
            (
                "callbacks_sent_total",
                "Events given to a push server.",
                &self.callbacks_sent,
            ),
            (
                "callbacks_failed_total",
                "Push servers that did not take an event.",
                &self.callbacks_failed,
            ),
            (
                "callbacks_gone_total",
                "Push subscriptions deleted after their callback.",
                &self.callbacks_gone,
            ),
            (
                "callbacks_skipped_total",
                "Events not given to a push server that fails or is slow.",
                &self.callbacks_skipped,
            ),
        ];
        let mut text = String::new();
        for (name, help, counter) in counters {
            let _ = writeln!(text, "# HELP inbox_relay_{name} {help}");
            let _ = writeln!(text, "# TYPE inbox_relay_{name} counter");
            let _ = writeln!(text, "inbox_relay_{name} {}", counter.get());
        }
        text
    }
}
