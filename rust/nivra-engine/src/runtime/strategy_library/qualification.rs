//! The published qualification rungs, `qualification.json` beside the
//! entries. The arena protocol's promotions determine each version's rung and
//! publish it here, so the executor, the desk menu and the choice watch read
//! eligibility from the library alone. A version with no published rung is a
//! candidate.
use super::{Library, write_temp};
use crate::runtime::Result;
use nivra_core::book::{SessionSlot, SleeveId};
use nivra_core::qualification::Rung;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;

pub(crate) const FILE: &str = "qualification.json";
const VERSION: u32 = 1;
const MAX_BYTES: u64 = 4 * 1024 * 1024;

/// One version's rung in one sleeve (and options slot).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PublishedRung {
    pub version: String,
    pub sleeve: SleeveId,
    pub slot: Option<SessionSlot>,
    pub rung: Rung,
    pub reason: String,
    pub clean_sessions: u32,
    pub required_sessions: u32,
    pub at_ms: i64,
}

/// Every published rung, in the order the store lists them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Rungs {
    version: u32,
    pub rungs: Vec<PublishedRung>,
}

impl Rungs {
    pub(crate) fn new(rungs: Vec<PublishedRung>) -> Self {
        Self {
            version: VERSION,
            rungs,
        }
    }

    pub(crate) fn of(
        &self,
        version: &str,
        sleeve: SleeveId,
        slot: Option<SessionSlot>,
    ) -> Option<&PublishedRung> {
        self.rungs
            .iter()
            .find(|r| r.version == version && r.sleeve == sleeve && r.slot == slot)
    }

    /// The rung `version` has reached; a version never published is a
    /// candidate.
    pub(crate) fn rung(&self, version: &str, sleeve: SleeveId, slot: Option<SessionSlot>) -> Rung {
        self.of(version, sleeve, slot)
            .map_or(Rung::Candidate, |r| r.rung)
    }

    /// The versions that may run in `sleeve` (and `slot`): eligible, or in
    /// probation while their arena has no eligible version.
    pub(crate) fn eligible(&self, sleeve: SleeveId, slot: Option<SessionSlot>) -> BTreeSet<String> {
        self.rungs
            .iter()
            .filter(|r| r.sleeve == sleeve && r.slot == slot && r.rung.qualified())
            .map(|r| r.version.clone())
            .collect()
    }
}

impl Library {
    /// The published rungs; none published yet reads as empty.
    pub(crate) fn rungs(&self) -> Result<Rungs> {
        let path = self.root.join(FILE);
        if !path.exists() {
            return Ok(Rungs::default());
        }
        let rungs: Rungs = serde_json::from_slice(
            &crate::read_bounded(&path, MAX_BYTES)
                .map_err(|_| "strategy_qualification_unreadable")?,
        )
        .map_err(|_| "strategy_qualification_invalid")?;
        if rungs.version != VERSION {
            return Err("strategy_qualification_invalid".into());
        }
        Ok(rungs)
    }

    /// Replace the published rungs when they differ, atomically and under
    /// the library lock. Returns whether the file changed.
    pub(crate) fn publish_rungs(&self, rungs: &Rungs) -> Result<bool> {
        let _lock = self.lock_library()?;
        if self.rungs().ok().as_ref() == Some(rungs) {
            return Ok(false);
        }
        let tmp = write_temp(&self.root, FILE, &serde_json::to_vec_pretty(rungs)?)?;
        fs::rename(&tmp, self.root.join(FILE))?;
        fs::File::open(&self.root)?.sync_all()?;
        Ok(true)
    }
}
