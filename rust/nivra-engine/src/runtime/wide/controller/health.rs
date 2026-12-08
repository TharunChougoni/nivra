//! Per-lane read failures and the debounced health note.
use super::quotes::ReadKind;
use serde_json::Value;
use std::collections::BTreeMap;

/// The last failure of each read lane. Only held reads gate new cash
/// decisions: an options, depth or scanner batch that fails leaves the cash
/// book's trading health alone. Any read that succeeds shows the broker
/// answers again, so it clears the held lane as well as its own.
#[derive(Default)]
pub(super) struct ReadFailures(BTreeMap<&'static str, String>);

impl ReadFailures {
    pub(super) fn record(&mut self, kind: ReadKind, failure: Option<String>) {
        match failure {
            Some(reason) => {
                self.0.insert(kind.name(), reason);
            }
            None => {
                self.0.remove(kind.name());
                self.0.remove(ReadKind::Held.name());
            }
        }
    }

    /// The failure that stops new cash decisions, if a held read failed.
    pub(super) fn trading(&self) -> Option<&str> {
        self.0.get(ReadKind::Held.name()).map(String::as_str)
    }

    /// Every lane's last failure, by lane name.
    pub(super) fn by_lane(&self) -> &BTreeMap<&'static str, String> {
        &self.0
    }

    pub(super) fn clear(&mut self) {
        self.0.clear();
    }
}

/// A health key is noted only once it holds for two passes in a row or for
/// five seconds, so a state that flips and flips back is not a transition.
#[derive(Default)]
pub(super) struct HealthNote {
    noted: Value,
    seen: Option<(Value, i64, u32)>,
}

const SETTLE_PASSES: u32 = 2;
const SETTLE_MS: i64 = 5_000;

impl HealthNote {
    /// The key to note now, when it differs from the last noted one and has
    /// settled.
    pub(super) fn settle(&mut self, key: Value, now: i64) -> Option<Value> {
        if key == self.noted {
            self.seen = None;
            return None;
        }
        let (since, passes) = match self.seen.take() {
            Some((seen, since, passes)) if seen == key => (since, passes + 1),
            _ => (now, 1),
        };
        if passes >= SETTLE_PASSES || now - since >= SETTLE_MS {
            self.noted = key.clone();
            return Some(key);
        }
        self.seen = Some((key, since, passes));
        None
    }

    /// Forget the last noted key, so the next settled one is noted again.
    pub(super) fn reset(&mut self) {
        self.noted = Value::Null;
        self.seen = None;
    }
}
