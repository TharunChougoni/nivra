//! A run's dashboard status, split at the controller thread.
use super::*;

/// What [`StrategyRun::status`] captures on the controller thread: the
/// in-memory `head` and what [`RunStatus::json`] needs to add the book's
/// recent actions, latency, refusals and fills elsewhere.
pub(in crate::runtime) struct RunStatus {
    pub(in crate::runtime) head: Value,
    pub(super) sleeve: SleeveId,
    pub(super) live_id: Option<String>,
    pub(super) library: Library,
    pub(super) pending_timings: VecDeque<latency::Timing>,
}

impl RunStatus {
    /// The full status, reading `db` and the library.
    pub(in crate::runtime) fn json(self, db: &Connection, p: &Portfolio) -> Value {
        let RunStatus {
            mut head,
            sleeve,
            live_id,
            library,
            pending_timings,
        } = self;
        let fills: Vec<_> = live_id
            .as_deref()
            .map(|id| {
                p.fills
                    .iter()
                    .rev()
                    .filter(|f| f.decision_id.as_deref() == Some(id))
                    .take(RECENT)
                    .collect()
            })
            .unwrap_or_default();
        let accepted_options: Vec<String> = library
            .options_entries()
            .unwrap_or_default()
            .into_iter()
            .map(|entry| entry.strategy_id)
            .collect();
        head["actions"] = json!(recent_actions(db, sleeve, &accepted_options).unwrap_or_default());
        head["latency"] = latency::summary(db, sleeve, &pending_timings)
            .unwrap_or_else(|_| json!({"error":"strategy_latency_unavailable"}));
        head["refusals"] = json!(
            super::super::recent_refusals(db, 50)
                .map(|rows| rows
                    .into_iter()
                    .filter(|r| r["source"]["kind"] == "strategy"
                        && r["action"]["instrument_key"].as_str().is_some_and(|key| {
                            nivra_core::market::Segment::from_key(key) == Some(sleeve.segment())
                        }))
                    .take(RECENT)
                    .collect::<Vec<_>>())
                .unwrap_or_default()
        );
        head["fills"] = json!(fills);
        head
    }
}
