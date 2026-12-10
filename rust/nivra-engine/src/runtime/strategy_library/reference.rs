//! The repository's `strategies/` directory, embedded in every build. The
//! workspace seeds it read-only for the lanes; the executor runs a named
//! action strategy from it as a labelled fallback. Paper only.
use super::super::Result;
use nivra_core::book::SleeveId;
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

/// The run ids of every shipped reference that trades `sleeve`.
pub(crate) fn run_ids(sleeve: SleeveId) -> Vec<String> {
    FILES
        .iter()
        .filter_map(|(path, _)| action(path.strip_suffix(".luau")?))
        .filter(|reference| reference.sleeve == sleeve)
        .map(|reference| reference.run_id())
        .collect()
}

/// Refuse a fallback list that names anything but an action reference of
/// `sleeve`, or a name twice.
pub(crate) fn validate_fallback(sleeve: SleeveId, names: &[String]) -> Result<()> {
    let mut seen = BTreeSet::new();
    if names.len() > 16
        || !names.iter().all(|name| {
            action(name).is_some_and(|reference| reference.sleeve == sleeve) && seen.insert(name)
        })
    {
        return Err(match sleeve {
            SleeveId::CashIntraday => "strategy_fallback_invalid",
            SleeveId::Options => "strategy_options_fallback_invalid",
            SleeveId::CashSwing => "strategy_swing_fallback_invalid",
        }
        .into());
    }
    Ok(())
}
