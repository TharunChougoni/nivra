//! Comparison evidence for desk decisions.
use crate::runtime::{Config, harness::research::comparison_evidence};
use serde_json::Value;
pub(crate) mod selection;

/// What this session's host comparisons say about the strategy that ran.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub(crate) enum Evidence {
    /// The host queued no comparison this session.
    #[default]
    None,
    /// A comparison this session started has not finished.
    Pending(Vec<String>),
    Refused(String),
    Finished {
        incumbent: String,
        policy_sha256: String,
        result: Value,
    },
}

/// The latest host comparison this session. An unreadable job directory is a
/// refusal, never a crash.
pub(crate) fn latest_comparison(c: &Config) -> Evidence {
    comparison_evidence(c, c.session)
        .unwrap_or_else(|_| Evidence::Refused("strategy_replay_jobs_unreadable".into()))
}
