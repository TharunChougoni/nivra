//! The repository's `strategies/` directory, embedded in every build. The
//! workspace seeds it read-only for the lanes; the executor runs a named
//! action strategy from it as a labelled fallback. Paper only.
use super::super::Result;
use nivra_core::sleeve::Sleeve;
use serde_json::Value;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Mutex,
};

/// `(path under strategies/, bytes)`, sorted by path.
pub(crate) const FILES: &[(&str, &[u8])] =
    include!(concat!(env!("OUT_DIR"), "/reference_strategies.rs"));

/// The run id a fallback carries in strategy actions, fills and refusals.
pub(crate) use nivra_core::decision::FALLBACK_PREFIX;

/// A `strategy_actions_v1` reference: `<name>.py` with a
/// `{"version":1,"params":{...}}` parameter file. `"sleeve":"options"` marks
/// one that buys Nifty options; every other reference trades cash.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ReferenceAction {
    pub name: &'static str,
    pub sleeve: Sleeve,
    pub source: &'static [u8],
    pub params: Value,
}

impl ReferenceAction {
    pub(crate) fn run_id(&self) -> String {
        format!("{FALLBACK_PREFIX}{}", self.name)
    }

    /// Build-time embedded action strategies are verified by the static AST
    /// unit test (`reference_action_strategies_pass_static_review`). Here we
    /// re-verify the static check is satisfied before running as fallback.
    /// A pass is kept for the process: the bytes are embedded, and every
    /// executor asks again on each library refresh from the controller thread.
    pub(crate) fn is_reviewed(&self, python_path: &Path) -> bool {
        static PASSED: Mutex<BTreeSet<(&'static str, PathBuf)>> = Mutex::new(BTreeSet::new());
        let key = (self.name, python_path.to_path_buf());
        let passed = || PASSED.lock().unwrap_or_else(|e| e.into_inner());
        if passed().contains(&key) {
            return true;
        }
        let reviewed = super::review::static_check(python_path, self.source, false).is_ok();
        if reviewed {
            passed().insert(key);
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
        let stem = path.strip_suffix(".py")?;
        (stem == name && !stem.contains('/')).then_some((stem, *bytes))
    })?;
    let params: Value = serde_json::from_slice(file(&format!("{name}.params.json"))?).ok()?;
    let sleeve = match params.get("sleeve") {
        None => Sleeve::Cash,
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
pub(crate) fn run_ids(sleeve: Sleeve) -> Vec<String> {
    FILES
        .iter()
        .filter_map(|(path, _)| action(path.strip_suffix(".py")?))
        .filter(|reference| reference.sleeve == sleeve)
        .map(|reference| reference.run_id())
        .collect()
}

/// Refuse a fallback list that names anything but an action reference of
/// `sleeve`, or a name twice.
pub(crate) fn validate_fallback(sleeve: Sleeve, names: &[String]) -> Result<()> {
    let mut seen = BTreeSet::new();
    if names.len() > 16
        || !names.iter().all(|name| {
            action(name).is_some_and(|reference| reference.sleeve == sleeve) && seen.insert(name)
        })
    {
        return Err(match sleeve {
            Sleeve::Cash => "strategy_fallback_invalid",
            Sleeve::Options => "strategy_options_fallback_invalid",
        }
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fallback_list_names_only_its_own_sleeves_strategies() {
        let names = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        let refusal = |sleeve, list: &[&str]| {
            validate_fallback(sleeve, &names(list)).map_err(|error| error.to_string())
        };
        let (cash, option) = ("vwap_trend", "nifty_option_orb_vwap");
        assert_eq!(refusal(Sleeve::Cash, &[cash]), Ok(()));
        assert_eq!(
            refusal(Sleeve::Options, &[option, "nifty_option_momentum_pullback"]),
            Ok(())
        );
        let cash_refused = Err("strategy_fallback_invalid".to_owned());
        let options_refused = Err("strategy_options_fallback_invalid".to_owned());
        assert_eq!(refusal(Sleeve::Cash, &[cash, option]), cash_refused);
        assert_eq!(refusal(Sleeve::Options, &[cash]), options_refused);
        assert_eq!(refusal(Sleeve::Options, &[option, option]), options_refused);
        assert_eq!(refusal(Sleeve::Options, &["missing"]), options_refused);
    }

    #[test]
    fn reference_action_strategies_pass_static_review() {
        let python = std::path::Path::new("/usr/bin/python3");
        if !python.is_file() {
            return;
        }
        let mut count = 0;
        for (path, _) in FILES {
            let Some(name) = path.strip_suffix(".py") else {
                continue;
            };
            if name.contains('/') {
                continue;
            }
            let Some(reference) = action(name) else {
                continue;
            };
            count += 1;
            assert!(
                reference.is_reviewed(python),
                "shipped action reference {name} failed static AST review"
            );
        }
        assert!(
            count >= 10,
            "expected shipped action references, found {count}"
        );
    }
}
