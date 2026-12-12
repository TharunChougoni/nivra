//! Last applied desk or host choice per sleeve and slot.
use crate::runtime::{Config, Result};
use chrono::NaiveDate;
use nivra_core::book::{SessionSlot, SleeveId};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static UPDATES: Mutex<()> = Mutex::new(());

const MAX_RECORD_BYTES: u64 = 64 * 1024;

/// What the selector chose for one sleeve at one cutoff, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Decision {
    /// The incumbent keeps the sleeve.
    Keep {
        reason: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        awaiting: Vec<String>,
    },
    /// No selected strategy takes new risk: the book stays on the configured
    /// fallback or in cash, and existing lots keep their exit protection.
    StandDown { reason: String },
    /// The named strategy takes new risk from the cutoff.
    Switch { to: String, reason: String },
}

/// One sleeve's selection record. The latest record is what the next scan, a
/// restart and the dashboard read; `triggers.ndjson` keeps the history.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SelectionRecord {
    /// The sleeve this selection governs.
    pub sleeve: SleeveId,
    /// Optional options session slot (`open`, `midday`, `afternoon`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<SessionSlot>,
    /// The authority that proposed: `host` rotation or an equity `lane` turn.
    pub authority: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    /// The session boundary this selection was made at.
    pub session: NaiveDate,
    /// The decision cutoff: only evidence submitted before it can win.
    pub cutoff_ms: i64,
    /// The sleeve's identity at the cutoff, when one took risk.
    pub incumbent: Option<String>,
    /// Whether the incumbent could take new risk at the cutoff.
    pub incumbent_eligible: bool,
    /// The challenger the comparable result named, when one was ahead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub challenger: Option<String>,
    /// The window the comparable result covered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<Value>,
    /// The paired after-cost result on the legs' common dates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comparable: Option<Value>,
    /// The cash baseline a stand-down keeps: no new risk, no return.
    pub cash_baseline: Value,
    pub decision: Decision,
    /// The comparison the decision read, when one existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Value>,
    /// An owner pin holds the sleeve: it outranks every selection.
    pub owner_pinned: bool,
    /// The frozen selection policy digest that governed this decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_sha256: Option<String>,
    /// The most recent session on which this sleeve switched strategies, used
    /// to enforce the frozen cooldown across restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_switch_session: Option<NaiveDate>,
    /// The next session boundary the sleeve is reviewed at.
    pub next_review: NaiveDate,
    pub at_ms: i64,
}

impl SelectionRecord {
    fn path(sessions: &Path, sleeve: SleeveId, slot: Option<SessionSlot>) -> PathBuf {
        let name = match slot {
            Some(slot) => format!("{}-{}.json", sleeve.as_str(), slot.as_str()),
            None => format!("{}.json", sleeve.as_str()),
        };
        sessions
            .join("strategy-rotation")
            .join("selection")
            .join(name)
    }

    /// The sleeve's latest selection record, if one was recorded.
    pub(crate) fn read(c: &Config, sleeve: SleeveId) -> Result<Option<Self>> {
        Self::read_slot(c, sleeve, None)
    }

    /// One `(sleeve, slot)`'s latest selection record, if recorded.
    pub(crate) fn read_slot(
        c: &Config,
        sleeve: SleeveId,
        slot: Option<SessionSlot>,
    ) -> Result<Option<Self>> {
        Self::read_at_slot(&crate::runtime::rollover::root(c)?, sleeve, slot)
    }

    pub(crate) fn read_at_slot(
        sessions: &Path,
        sleeve: SleeveId,
        slot: Option<SessionSlot>,
    ) -> Result<Option<Self>> {
        let path = Self::path(sessions, sleeve, slot);
        match std::fs::symlink_metadata(&path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("strategy_selection_unreadable".into()),
        }
        let bytes = crate::read_bounded(&path, MAX_RECORD_BYTES)
            .map_err(|_| "strategy_selection_unreadable")?;
        let record: Self = serde_json::from_slice(&bytes)?;
        if record.sleeve != sleeve || record.slot != slot {
            return Err("strategy_selection_sleeve_mismatch".into());
        }
        Ok(Some(record))
    }

    /// Record the decision, and say whether it changed. A scan that reaches
    /// the same decision for the same incumbent does not write the same
    /// record again.
    pub(crate) fn write(c: &Config, record: &Self) -> Result<bool> {
        let _update = UPDATES.lock().map_err(|_| "strategy_selection_lock")?;
        if Self::read_slot(c, record.sleeve, record.slot)?.is_some_and(|prior| {
            prior.session == record.session
                && prior.authority == record.authority
                && prior.turn_id == record.turn_id
                && prior.incumbent == record.incumbent
                && prior.challenger == record.challenger
                && prior.decision == record.decision
        }) {
            return Ok(false);
        }
        let path = Self::path(
            &crate::runtime::rollover::root(c)?,
            record.sleeve,
            record.slot,
        );
        let directory = path.parent().ok_or("strategy_selection_path_invalid")?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)?;
        crate::runtime::rollover::atomic(&path, &serde_json::to_value(record)?)?;
        Ok(true)
    }
}
