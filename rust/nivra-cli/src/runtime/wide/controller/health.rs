//! Per-lane read failures and the debounced health note.
use super::quotes::ReadKind;
use serde_json::Value;
use std::collections::BTreeMap;

/// The last failure of each read lane. Only held and plan reads gate new
/// cash decisions: an options, depth or scanner batch that fails leaves the
/// cash book's trading health alone. Any read that succeeds shows the broker
/// answers again, so it clears the trading lanes as well as its own; plan
/// reads wait on that, so a plan failure cannot hold itself.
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
                self.0.remove(ReadKind::Plan.name());
            }
        }
    }

    /// The failure that stops new cash decisions, if a held or plan read failed.
    pub(super) fn trading(&self) -> Option<&str> {
        [ReadKind::Held, ReadKind::Plan]
            .iter()
            .find_map(|kind| self.0.get(kind.name()).map(String::as_str))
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_failed_side_read_neither_gates_trading_nor_spams_health() {
        let mut failures = ReadFailures::default();
        for kind in [
            ReadKind::Options,
            ReadKind::Depth,
            ReadKind::Scanner {
                metadata_only: false,
            },
        ] {
            failures.record(kind, Some("read_timeout".into()));
        }
        assert_eq!(failures.trading(), None, "side lanes never gate trading");
        assert_eq!(failures.by_lane().len(), 3);
        failures.record(ReadKind::Plan, Some("read_timeout".into()));
        assert_eq!(failures.trading(), Some("read_timeout"));
        // Any answered read shows the broker is back.
        failures.record(ReadKind::Depth, None);
        assert_eq!(failures.trading(), None);
        assert_eq!(failures.by_lane().len(), 2);

        let mut note = HealthNote::default();
        let ok = json!({"health":"ok"});
        let flaky = json!({"health":"ok","read_failure":"read_timeout"});
        assert_eq!(note.settle(ok.clone(), 0), None);
        assert_eq!(note.settle(ok.clone(), 100), Some(ok.clone()));
        // A failure that clears on the next pass is never a transition.
        for at in (200..2_000).step_by(200) {
            let key = if at % 400 == 0 { &flaky } else { &ok };
            assert_eq!(note.settle(key.clone(), at), None, "at {at}");
        }
        // One that persists is noted once.
        assert_eq!(note.settle(flaky.clone(), 3_000), None);
        assert_eq!(note.settle(flaky.clone(), 3_100), Some(flaky.clone()));
        assert_eq!(note.settle(flaky, 3_200), None);
    }
}
