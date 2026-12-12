//! The owner's strategy control log (`strategy-library/controls.json`): pins,
//! disables, rollbacks and the desk's lane choices, and the pure folds the
//! engine and the dashboard both read it with.
use crate::book::{SessionSlot, SleeveId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Records written before lane choices named a sleeve chose the cash strategy,
/// and a cash choice is still written without one.
fn cash_sleeve() -> SleeveId {
    SleeveId::CashIntraday
}
fn is_cash_sleeve(sleeve: &SleeveId) -> bool {
    *sleeve == SleeveId::CashIntraday
}

/// A control record. `rollback` disables `from` and pins `to`; `lane_select`
/// is the desk lane's strategy choice for one sleeve (`strategy_id: None`
/// stands down). A pin or unpin names its sleeve, the cash intraday sleeve
/// when absent. An owner pin, rollback or disable always overrides a cash or
/// swing choice; options versions are never pinned, only disabled.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Control {
    Pin {
        #[serde(default = "cash_sleeve", skip_serializing_if = "is_cash_sleeve")]
        sleeve: SleeveId,
        strategy_id: String,
    },
    Unpin {
        #[serde(default = "cash_sleeve", skip_serializing_if = "is_cash_sleeve")]
        sleeve: SleeveId,
    },
    Disable {
        strategy_id: String,
    },
    Enable {
        strategy_id: String,
    },
    Rollback {
        from: String,
        to: String,
    },
    LaneSelect {
        #[serde(default = "cash_sleeve", skip_serializing_if = "is_cash_sleeve")]
        sleeve: SleeveId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        slot: Option<SessionSlot>,
        strategy_id: Option<String>,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
        /// The execution digest (the engine's choice policy) the choice was
        /// made under. A choice counts only under the same digest.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        policy_sha256: Option<String>,
    },
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlRecord {
    pub at_ms: i64,
    pub control: Control,
}
impl ControlRecord {
    pub fn lane_selection(&self) -> Option<LaneSelection> {
        let Control::LaneSelect {
            sleeve,
            slot,
            strategy_id,
            reason,
            turn_id,
            policy_sha256,
        } = &self.control
        else {
            return None;
        };
        Some(LaneSelection {
            sleeve: *sleeve,
            slot: *slot,
            strategy_id: strategy_id.clone(),
            reason: reason.clone(),
            at_ms: self.at_ms,
            turn_id: turn_id.clone(),
            policy_sha256: policy_sha256.clone(),
        })
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LaneSelection {
    #[serde(default = "cash_sleeve", skip_serializing_if = "is_cash_sleeve")]
    pub sleeve: SleeveId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<SessionSlot>,
    pub strategy_id: Option<String>,
    pub reason: String,
    pub at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_sha256: Option<String>,
}
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlLog {
    pub version: u32,
    pub controls: Vec<ControlRecord>,
}

/// The versions the owner disabled, folded from the control log.
pub fn disabled(controls: &[ControlRecord]) -> BTreeSet<String> {
    let mut disabled = BTreeSet::new();
    for record in controls {
        match &record.control {
            Control::Disable { strategy_id } => {
                disabled.insert(strategy_id.clone());
            }
            Control::Enable { strategy_id } => {
                disabled.remove(strategy_id);
            }
            Control::Rollback { from, .. } => {
                disabled.insert(from.clone());
            }
            Control::Pin { .. } | Control::Unpin { .. } | Control::LaneSelect { .. } => {}
        }
    }
    disabled
}

/// The version the owner pinned in `sleeve`, folded from the control log. A
/// rollback pins in the cash intraday sleeve.
pub fn pinned(controls: &[ControlRecord], sleeve: SleeveId) -> Option<String> {
    let mut pinned = None;
    for record in controls {
        match &record.control {
            Control::Pin {
                sleeve: s,
                strategy_id,
            } if *s == sleeve => pinned = Some(strategy_id.clone()),
            Control::Rollback { to, .. } if sleeve == SleeveId::CashIntraday => {
                pinned = Some(to.clone())
            }
            Control::Unpin { sleeve: s } if *s == sleeve => pinned = None,
            _ => {}
        }
    }
    pinned
}
