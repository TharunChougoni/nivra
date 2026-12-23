//! The repository's `strategies/` directory, embedded in every build. The
//! workspace seeds it read-only for the lanes; the executor runs a named
//! action strategy from it as a labelled fallback. Paper only.
use super::super::Result;
use nivra_core::book::{SessionSlot, SleeveId, SlotSchedule};
use serde_json::Value;
use std::{collections::BTreeSet, sync::Mutex};

/// `(path under strategies/, bytes)`, sorted by path.
pub(crate) const FILES: &[(&str, &[u8])] =
    include!(concat!(env!("OUT_DIR"), "/reference_strategies.rs"));

/// The run id a fallback carries in strategy actions, fills and refusals.
pub(crate) use nivra_core::decision::FALLBACK_PREFIX;

/// A `strategy_actions_luau_v1` reference: `<name>.luau` with a
/// `{"version":1,"params":{...}}` parameter file. `"sleeve":"options"` marks
/// one that buys Nifty options; every other reference trades cash.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ReferenceAction {
    pub name: &'static str,
    pub sleeve: SleeveId,
    pub source: &'static [u8],
    pub params: Value,
}

/// An `archive_bars_luau_v1` daily reference: `<name>.luau` with a
/// `{"abi":"archive_bars_luau_v1","unit":"day","params":{...}}` parameter file.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ReferenceSwing {
    pub name: &'static str,
    pub source: &'static [u8],
    pub params: Value,
}

impl ReferenceAction {
    pub(crate) fn run_id(&self) -> String {
        format!("{FALLBACK_PREFIX}{}", self.name)
    }

    /// The embedded source passes the same static check as a library entry. A
    /// pass is kept for the process: the bytes are embedded, and every executor
    /// asks again on each library refresh from the controller thread.
    pub(crate) fn is_reviewed(&self) -> bool {
        static PASSED: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());
        let passed = || PASSED.lock().unwrap_or_else(|e| e.into_inner());
        if passed().contains(self.name) {
            return true;
        }
        let reviewed = super::review::luau_static_check(self.source).is_ok();
        if reviewed {
            passed().insert(self.name);
        }
        reviewed
    }

    /// The `(first_entry_minute, last_entry_minute)` IST window declared in
    /// the reference's params, when both integers are present and ordered.
    pub(crate) fn entry_window(&self) -> Option<(u32, u32)> {
        let first = u32::try_from(self.params.get("first_entry_minute")?.as_u64()?).ok()?;
        let last = u32::try_from(self.params.get("last_entry_minute")?.as_u64()?).ok()?;
        (first < last).then_some((first, last))
    }

    /// Configured `stop_bps` declared in the reference's params, if any.
    pub(crate) fn stop_bps(&self) -> Option<f64> {
        let val = self.params.get("stop_bps")?;
        val.as_f64()
            .or_else(|| val.as_str().and_then(|s| s.parse().ok()))
            .filter(|v| v.is_finite() && *v > 0.0)
    }

    /// True when this reference's declared entry window fits inside `slot`
    /// under `schedule` (dedicated to that options session slot rather than
    /// spanning all day).
    pub(crate) fn slot_dedicated(&self, slot: SessionSlot, schedule: SlotSchedule) -> bool {
        let Some((first, last)) = self.entry_window() else {
            return false;
        };
        let window = schedule.window(slot);
        first >= window.entry_from && last <= window.flatten_at
    }

    /// True when this reference's declared entry window overlaps `slot`'s entry
    /// window under `schedule` (or when no entry window is declared).
    pub(crate) fn slot_overlaps(&self, slot: SessionSlot, schedule: SlotSchedule) -> bool {
        let Some((first, last)) = self.entry_window() else {
            return true;
        };
        let window = schedule.window(slot);
        first < window.entry_until && last > window.entry_from
    }
}

/// Rank configured options fallbacks for `slot` under `schedule`: dedicated
/// slot strategies first, then other overlapping strategies, preserving
/// configured order within each tier. Strategies whose entry window does not
/// overlap `slot` are excluded (falling back to all reviewed options fallbacks
/// only when none overlap `slot`).
pub(crate) fn ranked_options_fallbacks(
    fallback: &[String],
    slot: Option<SessionSlot>,
    schedule: SlotSchedule,
) -> Vec<ReferenceAction> {
    let reviewed: Vec<ReferenceAction> = fallback
        .iter()
        .filter_map(|name| {
            action(name).filter(|r| r.sleeve == SleeveId::Options && r.is_reviewed())
        })
        .collect();
    let Some(slot) = slot else {
        return reviewed;
    };
    let mut dedicated = Vec::new();
    let mut overlapping = Vec::new();
    for r in &reviewed {
        if r.slot_dedicated(slot, schedule) {
            dedicated.push(r.clone());
        } else if r.slot_overlaps(slot, schedule) {
            overlapping.push(r.clone());
        }
    }
    dedicated.extend(overlapping);
    if dedicated.is_empty() {
        reviewed
    } else {
        dedicated
    }
}

impl ReferenceSwing {
    pub(crate) fn run_id(&self) -> String {
        format!("{FALLBACK_PREFIX}{}", self.name)
    }

    /// The embedded bar source passes the same hardened bar sandbox static
    /// check as an accepted swing library entry.
    pub(crate) fn is_reviewed(&self) -> bool {
        static PASSED: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());
        let passed = || PASSED.lock().unwrap_or_else(|e| e.into_inner());
        if passed().contains(self.name) {
            return true;
        }
        let reviewed =
            super::review::review_bar_source(self.source, &self.params.to_string(), None, 0)
                .is_ok();
        if reviewed {
            passed().insert(self.name);
        }
        reviewed
    }
}

fn file(path: &str) -> Option<&'static [u8]> {
    FILES
        .iter()
        .find(|(p, _)| *p == path)
        .map(|(_, bytes)| *bytes)
}

/// The named action reference, or `None` when it is missing or a bar strategy.
pub(crate) fn action(name: &str) -> Option<ReferenceAction> {
    let (name, source) = FILES.iter().find_map(|(path, bytes)| {
        let stem = path.strip_suffix(".luau")?;
        (stem == name && !stem.contains('/')).then_some((stem, *bytes))
    })?;
    let params: Value = serde_json::from_slice(file(&format!("{name}.params.json"))?).ok()?;
    let sleeve = match params.get("sleeve") {
        None => SleeveId::CashIntraday,
        Some(sleeve) => serde_json::from_value(sleeve.clone()).ok()?,
    };
    (params["version"] == 1 && params["params"].is_object()).then(|| ReferenceAction {
        name,
        sleeve,
        source,
        params: params["params"].clone(),
    })
}

/// The named daily bar swing reference, or `None` when missing or not a daily
/// `archive_bars_luau_v1` strategy.
pub(crate) fn swing(name: &str) -> Option<ReferenceSwing> {
    let (name, source) = FILES.iter().find_map(|(path, bytes)| {
        let stem = path.strip_suffix(".luau")?;
        (stem == name && !stem.contains('/')).then_some((stem, *bytes))
    })?;
    let params: Value = serde_json::from_slice(file(&format!("{name}.params.json"))?).ok()?;
    (params["abi"] == "archive_bars_luau_v1"
        && params["unit"] == "day"
        && params["params"].is_object())
    .then(|| ReferenceSwing {
        name,
        source,
        params: params["params"].clone(),
    })
}

/// The run ids of every shipped reference that trades `sleeve`.
pub(crate) fn run_ids(sleeve: SleeveId) -> Vec<String> {
    if sleeve == SleeveId::CashSwing {
        return FILES
            .iter()
            .filter_map(|(path, _)| swing(path.strip_suffix(".luau")?))
            .map(|reference| reference.run_id())
            .collect();
    }
    FILES
        .iter()
        .filter_map(|(path, _)| action(path.strip_suffix(".luau")?))
        .filter(|reference| reference.sleeve == sleeve)
        .map(|reference| reference.run_id())
        .collect()
}

/// Refuse a fallback list that names anything but a shipped reference of
/// `sleeve`, or a name twice.
pub(crate) fn validate_fallback(sleeve: SleeveId, names: &[String]) -> Result<()> {
    let mut seen = BTreeSet::new();
    let valid = |name: &String| match sleeve {
        SleeveId::CashSwing => swing(name).is_some(),
        SleeveId::CashIntraday | SleeveId::Options => {
            action(name).is_some_and(|reference| reference.sleeve == sleeve)
        }
    };
    if names.len() > 16 || !names.iter().all(|name| valid(name) && seen.insert(name)) {
        return Err(match sleeve {
            SleeveId::CashIntraday => "strategy_fallback_invalid",
            SleeveId::Options => "strategy_options_fallback_invalid",
            SleeveId::CashSwing => "strategy_swing_fallback_invalid",
        }
        .into());
    }
    Ok(())
}
