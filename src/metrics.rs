use std::fmt::Write;

use nostr_push_server::metrics::Counter;

/// What a service holds: messages, or files.
pub struct Stored {
    pub count: u64,
    pub bytes: u64,
    pub max_bytes: u64,
}

/// Counts for the whole server: nothing here tells one user from another.
#[derive(Default)]
pub struct Metrics {
    pub accepted: Counter,
    pub refused: Counter,
    pub callbacks_sent: Counter,
    pub callbacks_failed: Counter,
    pub callbacks_gone: Counter,
    pub callbacks_skipped: Counter,
    pub files_taken: Counter,
    pub files_refused: Counter,
}

impl Metrics {
    pub fn render_relay(&self, stored: &Stored) -> String {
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
        render("inbox_relay", &counters, stored)
    }

    pub fn render_files(&self, stored: &Stored) -> String {
        let counters = [
            ("taken_total", "Files uploaded.", &self.files_taken),
            ("refused_total", "Uploads refused.", &self.files_refused),
        ];
        render("file_server", &counters, stored)
    }
}

fn render(service: &str, counters: &[(&str, &str, &Counter)], stored: &Stored) -> String {
    let mut text = String::new();
    let mut add = |name: &str, kind: &str, help: &str, value: u64| {
        let _ = writeln!(text, "# HELP {service}_{name} {help}");
        let _ = writeln!(text, "# TYPE {service}_{name} {kind}");
        let _ = writeln!(text, "{service}_{name} {value}");
    };
    for (name, help, counter) in counters {
        add(name, "counter", help, counter.get());
    }
    add("stored", "gauge", "What it holds.", stored.count);
    add("stored_bytes", "gauge", "Its size.", stored.bytes);
    let help = "The size past which it refuses more.";
    add("stored_bytes_max", "gauge", help, stored.max_bytes);
    text
}
