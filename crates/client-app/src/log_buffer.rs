use parking_lot::Mutex;
use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, LazyLock};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::Layer;

const MAX_LOG_ENTRIES: usize = 250;

#[derive(Clone, Debug)]
pub struct LogEntry {
    pub level: Level,
    pub target: String,
    pub message: String,
}

#[derive(Default)]
struct LogBuffer {
    entries: VecDeque<Arc<LogEntry>>,
    revision: u64,
}

impl LogBuffer {
    fn push(&mut self, entry: Arc<LogEntry>) {
        if self.entries.len() >= MAX_LOG_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back(entry);
        self.revision = self.revision.wrapping_add(1);
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.revision = self.revision.wrapping_add(1);
    }
}

#[derive(Default)]
pub(crate) struct LogSnapshot {
    revision: u64,
    pub(crate) entries: Vec<Arc<LogEntry>>,
}

impl LogSnapshot {
    pub(crate) fn refresh(&mut self) -> bool {
        self.refresh_from(&GLOBAL_LOGS)
    }

    fn refresh_from(&mut self, buffer: &Mutex<LogBuffer>) -> bool {
        let logs = buffer.lock();
        if logs.revision == self.revision {
            return false;
        }
        let entries = logs.entries.iter().cloned().collect();
        self.revision = logs.revision;
        drop(logs);
        self.entries = entries;
        true
    }
}

static GLOBAL_LOGS: LazyLock<Mutex<LogBuffer>> = LazyLock::new(|| Mutex::new(LogBuffer::default()));

pub fn snapshot_logs() -> Vec<LogEntry> {
    let mut snapshot = LogSnapshot::default();
    snapshot.refresh();
    snapshot
        .entries
        .iter()
        .map(|entry| entry.as_ref().clone())
        .collect()
}

pub fn clear_logs() {
    GLOBAL_LOGS.lock().clear();
}

struct MessageVisitor {
    message: String,
}

impl tracing::field::Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?} {}", self.message).trim_end().to_owned();
        } else if self.message.is_empty() {
            self.message = format!("{}={:?}", field.name(), value);
        } else {
            self.message
                .push_str(&format!(" {}={:?}", field.name(), value));
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message = format!("{value} {}", self.message).trim_end().to_owned();
        } else if self.message.is_empty() {
            self.message = format!("{}={}", field.name(), value);
        } else {
            self.message
                .push_str(&format!(" {}={}", field.name(), value));
        }
    }
}

pub struct InAppLogLayer;

impl<S: Subscriber> Layer<S> for InAppLogLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut visitor = MessageVisitor {
            message: String::new(),
        };
        event.record(&mut visitor);

        let meta = event.metadata();
        let entry = Arc::new(LogEntry {
            level: *meta.level(),
            target: meta.target().to_string(),
            message: visitor.message,
        });
        GLOBAL_LOGS.lock().push(entry);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn snapshots_reuse_entries_and_detect_rotation_and_clear() {
        use super::*;
        let logs = Mutex::new(LogBuffer::default());
        let mut snapshot = LogSnapshot::default();
        let add = |index: usize| {
            logs.lock().push(Arc::new(LogEntry {
                level: Level::INFO,
                target: "fixture".into(),
                message: index.to_string(),
            }))
        };
        for index in 0..MAX_LOG_ENTRIES {
            add(index);
        }
        assert!(snapshot.refresh_from(&logs));
        let second = Arc::clone(&snapshot.entries[1]);
        assert!(!snapshot.refresh_from(&logs));
        add(MAX_LOG_ENTRIES);
        assert!(snapshot.refresh_from(&logs));
        assert_eq!(snapshot.entries.len(), MAX_LOG_ENTRIES);
        assert!(Arc::ptr_eq(&second, &snapshot.entries[0]));
        logs.lock().clear();
        assert!(snapshot.refresh_from(&logs));
        assert!(snapshot.entries.is_empty());
    }

    #[test]
    fn logs_include_structured_context() {
        use tracing_subscriber::prelude::*;
        let sub = tracing_subscriber::registry().with(super::InAppLogLayer);
        tracing::subscriber::with_default(sub, || {
            tracing::warn!(session_id = 1234, codec = "AVC", "context test")
        });
        assert!(super::snapshot_logs()
            .iter()
            .any(|e| e.message.contains("context test")
                && e.message.contains("session_id=1234")
                && e.message.contains("AVC")));
    }
}
