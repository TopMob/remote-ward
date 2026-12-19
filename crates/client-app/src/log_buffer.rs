use parking_lot::Mutex;
use std::collections::VecDeque;
use std::fmt;
use std::sync::LazyLock;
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

static GLOBAL_LOGS: LazyLock<Mutex<VecDeque<LogEntry>>> =
    LazyLock::new(|| Mutex::new(VecDeque::with_capacity(MAX_LOG_ENTRIES)));

pub fn snapshot_logs() -> Vec<LogEntry> {
    GLOBAL_LOGS.lock().iter().cloned().collect()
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
        let mut logs = GLOBAL_LOGS.lock();
        if logs.len() >= MAX_LOG_ENTRIES {
            logs.pop_front();
        }
        logs.push_back(LogEntry {
            level: *meta.level(),
            target: meta.target().to_string(),
            message: visitor.message,
        });
    }
}

#[cfg(test)]
mod tests {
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
