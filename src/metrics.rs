use std::fmt::Write;

use nostr_push_server::metrics::Counter;

/// What a service holds: messages, the data of apps, or files.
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
    pub fn render_relay(&self, messages: &Stored, data: &Stored) -> String {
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
        let mut text = render("inbox_relay", &counters, messages);
        add_stored(&mut text, "inbox_relay_data", data);
        text
    }

    pub fn render_files(&self, stored: &Stored) -> String {
        let counters = [
            ("taken_total", "Files uploaded.", &self.files_taken),
            ("refused_total", "Uploads refused.", &self.files_refused),
        ];
        render("file_server", &counters, stored)
    }
}

/// The relays of calls that are open, how many there may be, and what they carried.
pub fn render_turn((open, max): (usize, usize), bytes: u64) -> String {
    let mut text = String::new();
    for (name, kind, help, value) in [
        ("relays", "gauge", "Relays of calls open now.", open as u64),
        ("relays_max", "gauge", "How many there may be.", max as u64),
        ("bytes_total", "counter", "What they carried.", bytes),
    ] {
        add(&mut text, &format!("turn_{name}"), kind, help, value);
    }
    text
}

fn add(text: &mut String, name: &str, kind: &str, help: &str, value: u64) {
    let _ = writeln!(text, "# HELP {name} {help}");
    let _ = writeln!(text, "# TYPE {name} {kind}");
    let _ = writeln!(text, "{name} {value}");
}

fn add_stored(text: &mut String, name: &str, stored: &Stored) {
    let help = "The size past which it refuses more.";
    for (suffix, help, value) in [
        ("stored", "What it holds.", stored.count),
        ("stored_bytes", "Its size.", stored.bytes),
        ("stored_bytes_max", help, stored.max_bytes),
    ] {
        add(text, &format!("{name}_{suffix}"), "gauge", help, value);
    }
}

fn render(service: &str, counters: &[(&str, &str, &Counter)], stored: &Stored) -> String {
    let mut text = String::new();
    for (name, help, counter) in counters {
        let name = format!("{service}_{name}");
        add(&mut text, &name, "counter", help, counter.get());
    }
    add_stored(&mut text, service, stored);
    text
}
