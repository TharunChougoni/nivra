//! The action-strategy library: accepted `strategy_actions_luau_v1` versions,
//! kept beside the dated session books so no session archive holds them.
//!
//! ```text
//! <sessions_root>/strategy-library/
//!   entries/<strategy_id>.json   accepted replay for each (source, params)
//!   options-entries/<strategy_id>.json   one accepted options version
//!   sources/<source_sha256>.luau   content-addressed strategy source
//!   reports/<report_sha256>.json content-addressed acceptance replay
//!   controls.json                owner pin/disable/rollback log, append-only
//!   holdouts.json                which strategy each held-out date graded
//! ```
//!
//! Every file is written to a temporary name, synced and then linked or
//! renamed into place, so a crash leaves either the old state or the new one.
//! Reacceptance on a new engine or adapter replaces the entry atomically. The
//! old report remains content-addressed, and owner controls keep the same id.
use super::file_stamp::FileStamp;
use super::{Config, Result, rollover};
use crate::canonical_json::{bytes as artifact_bytes, sha256 as artifact_sha256};
use acceptance::Accepted;
use chrono::NaiveDate;
use fs2::FileExt;
use nivra_core::book::SleeveId;
use nivra_core::replay::digest;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::atomic::{AtomicU64, Ordering},
};

pub(crate) mod acceptance;
pub(crate) mod choice;
pub(crate) mod options;
pub(crate) mod qualification;
pub(crate) mod reference;
pub(crate) mod review;
pub(crate) mod swing;
pub(crate) use swing::SwingEntry;

const ENTRY_VERSION: u32 = 3;
const MAX_ENTRY_BYTES: u64 = 65_536;
const MAX_SOURCE_BYTES: u64 = 262_144;
const MAX_CONTROLS_BYTES: u64 = 4 * 1024 * 1024;
const MAX_HOLDOUTS_BYTES: u64 = 1024 * 1024;

/// Identity of the atomically published strategy choices. Sources and reports
/// are content-addressed and verified when the controller resolves a choice.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ChoiceRevision([Option<FileStamp>; 4]);

/// Who wrote the strategy, where known.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Author {
    pub lane: String,
    pub model: Option<String>,
    pub model_revision: Option<u64>,
    pub turn_id: Option<String>,
    pub session: Option<NaiveDate>,
}

/// One accepted strategy version and its latest build-compatible replay.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    pub entry_version: u32,
    /// SHA-256 of the canonical `{abi, source_sha256, params}`.
    pub strategy_id: String,
    pub abi: String,
    pub source_sha256: String,
    pub params: Value,
    pub author: Author,
    pub report_sha256: String,
    pub summary: Value,
    pub tape_dates: Vec<String>,
    pub acceptance: EntryAcceptance,
    /// What this version is and where it may run, derived from the accepted
    /// report at registration and re-derived from the stored report on every
    /// read. Eligibility here never says "runs now"; the control log does.
    pub metadata: nivra_core::strategy_metadata::StrategyMetadata,
    pub review: review::EntryReview,
    pub registered_at_ms: i64,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EntryAcceptance {
    pub verdict: String,
    pub thresholds: acceptance::Thresholds,
}

pub(crate) fn strategy_id(source_sha256: &str, params: &Value) -> Result<String> {
    Ok(artifact_sha256(
        &json!({"abi":super::strategy::ABI,"source_sha256":source_sha256,"params":params}),
    )?)
}

/// The build-specific reason an accepted entry cannot run here.
pub(crate) fn build_mismatch(report: &Value) -> Option<&'static str> {
    if report["engine_sha256"].as_str() != Some(&nivra_core::replay::engine_fingerprint()) {
        Some("strategy_engine_changed")
    } else if report["adapter_sha256"].as_str() != Some(&super::strategy::replay::adapter_sha256())
    {
        Some("strategy_adapter_changed")
    } else {
        None
    }
}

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
pub(crate) enum Control {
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
        slot: Option<nivra_core::book::SessionSlot>,
        strategy_id: Option<String>,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
        /// The execution digest ([`choice::ChoicePolicy`]) the choice was
        /// made under. A choice counts only under the same digest.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        policy_sha256: Option<String>,
    },
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ControlRecord {
    pub at_ms: i64,
    pub control: Control,
}
impl ControlRecord {
    fn lane_selection(&self) -> Option<LaneSelection> {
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
pub(crate) struct LaneSelection {
    #[serde(default = "cash_sleeve", skip_serializing_if = "is_cash_sleeve")]
    pub sleeve: SleeveId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<nivra_core::book::SessionSlot>,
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
struct ControlLog {
    version: u32,
    controls: Vec<ControlRecord>,
}

/// One acceptance attempt over a held-out part of a recorded window. The
/// held-out dates are spent by the attempt, so a later candidate cannot use the
/// same dates to tune against.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HoldoutUse {
    pub strategy_id: String,
    pub source_sha256: String,
    pub report_sha256: String,
    pub sessions: Vec<NaiveDate>,
    pub from_ms: i64,
    pub to_ms: i64,
    /// `accepted` or `rejected`.
    pub verdict: String,
    pub at_ms: i64,
}
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HoldoutLog {
    version: u32,
    uses: Vec<HoldoutUse>,
}

/// The library folded with its control log.
#[derive(Debug, Default)]
pub(crate) struct Resolved {
    /// In registration order, oldest first.
    pub entries: Vec<Entry>,
    pub disabled: BTreeSet<String>,
    /// Versions on the eligible qualification rung.
    pub qualified: BTreeSet<String>,
    pub pinned: Option<String>,
    pub lane_selection: Option<LaneSelection>,
    /// The pinned entry when registered and enabled, else the lane's
    /// selection when present (with `None` standing down), else the newest
    /// eligible one.
    pub active: Option<String>,
}
impl Resolved {
    /// Enabled versions on the eligible qualification rung, oldest first.
    pub(crate) fn eligible(&self) -> impl DoubleEndedIterator<Item = &Entry> {
        self.entries.iter().filter(|e| {
            !self.disabled.contains(&e.strategy_id) && self.qualified.contains(&e.strategy_id)
        })
    }
    fn status(&self, id: &str) -> &'static str {
        if self.active.as_deref() == Some(id) {
            "active"
        } else if self.disabled.contains(id) {
            "disabled"
        } else if self.qualified.contains(id) {
            "eligible"
        } else {
            "not_qualified"
        }
    }
    /// The eligible entry registered just before the active one.
    fn previous(&self) -> Option<&Entry> {
        let active = self.active.as_ref()?;
        let eligible: Vec<&Entry> = self.eligible().collect();
        let at = eligible.iter().position(|e| &e.strategy_id == active)?;
        at.checked_sub(1).map(|i| eligible[i])
    }
}

/// The lane's latest choice for `sleeve` (and `slot` when given). With
/// `policy`, a choice made under another planner policy (or none recorded) is
/// ignored.
fn latest_choice(
    controls: &[ControlRecord],
    sleeve: SleeveId,
    slot: Option<nivra_core::book::SessionSlot>,
    policy: Option<&str>,
) -> Option<LaneSelection> {
    controls
        .iter()
        .rev()
        .filter_map(ControlRecord::lane_selection)
        .find(|choice| {
            choice.sleeve == sleeve
                && choice.slot == slot
                && policy.is_none_or(|policy| choice.policy_sha256.as_deref() == Some(policy))
        })
}

/// The versions the owner disabled, folded from the control log.
pub(crate) fn disabled(controls: &[ControlRecord]) -> BTreeSet<String> {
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
pub(crate) fn pinned(controls: &[ControlRecord], sleeve: SleeveId) -> Option<String> {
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

/// Pure fold of the entries, the control log and the qualified versions for
/// the cash sleeve, the only one the library holds versions for. `policy`
/// binds the lane choice as in [`latest_choice`]. An owner pin runs a
/// registered version whatever its rung; the lane's choice and the newest
/// fallback need the eligible rung.
pub(crate) fn resolve(
    mut entries: Vec<Entry>,
    controls: &[ControlRecord],
    policy: Option<&str>,
    qualified: BTreeSet<String>,
) -> Resolved {
    entries.sort_by(|a, b| {
        (a.registered_at_ms, &a.strategy_id).cmp(&(b.registered_at_ms, &b.strategy_id))
    });
    let lane_selection = latest_choice(controls, SleeveId::CashIntraday, None, policy);
    let disabled = disabled(controls);
    let pinned = pinned(controls, SleeveId::CashIntraday);
    let registered =
        |id: &String| !disabled.contains(id) && entries.iter().any(|e| &e.strategy_id == id);
    let eligible = |id: &String| registered(id) && qualified.contains(id);
    let newest_eligible = || {
        entries
            .iter()
            .rev()
            .find(|e| eligible(&e.strategy_id))
            .map(|e| e.strategy_id.clone())
    };
    let active = if let Some(pin) = pinned.clone().filter(registered) {
        Some(pin)
    } else if let Some(selection) = &lane_selection {
        match &selection.strategy_id {
            Some(id) if eligible(id) => Some(id.clone()),
            Some(_) => newest_eligible(),
            None => None,
        }
    } else {
        newest_eligible()
    };
    Resolved {
        entries,
        disabled,
        qualified,
        pinned,
        lane_selection,
        active,
    }
}

pub(crate) struct Registration {
    pub entry: Entry,
    pub status: RegistrationStatus,
}

/// A validated lane choice, before it is recorded.
pub(crate) struct Checked {
    /// The full accepted id, or `fallback:<name>`.
    pub strategy_id: Option<String>,
    /// The library as it was when the choice was checked.
    pub resolved: Resolved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RegistrationStatus {
    Registered,
    AlreadyRegistered,
    Reaccepted,
}

#[derive(Clone)]
pub(crate) struct Library {
    root: PathBuf,
}

/// The library beside the dated session books.
pub(crate) fn root(c: &Config) -> Result<PathBuf> {
    Ok(rollover::root(c)?.join("strategy-library"))
}

impl Library {
    pub(crate) fn at(root: PathBuf) -> Self {
        Self { root }
    }

    /// Read the cached safe review for `source_sha256` if it matches the
    /// current runner and review-policy versions.
    pub(crate) fn cached_review(&self, source_sha256: &str) -> Option<review::EntryReview> {
        let path = self
            .root
            .join("reviews")
            .join(format!("{source_sha256}.json"));
        let bytes = crate::read_bounded(&path, MAX_ENTRY_BYTES).ok()?;
        let parsed: review::EntryReview = serde_json::from_slice(&bytes).ok()?;
        parsed.is_current(source_sha256).then_some(parsed)
    }

    /// The earlier acceptance attempt whose held-out dates overlap `sessions`
    /// and graded a different strategy. One held-out date grades one strategy;
    /// the same source and params may be replayed to reproduce a verdict.
    pub(crate) fn holdout_use(
        &self,
        sessions: &[NaiveDate],
        strategy_id: &str,
    ) -> Result<Option<HoldoutUse>> {
        Ok(self.holdouts()?.into_iter().find(|used| {
            used.strategy_id != strategy_id
                && used
                    .sessions
                    .iter()
                    .any(|day| sessions.iter().any(|held| held == day))
        }))
    }

    /// Every held-out date this library has spent, whoever spent it. A
    /// diagnostic reads the dates alone: it compares strategies, it does not
    /// grade, so the per-strategy rule above would let it reach a spent date.
    pub(crate) fn spent_holdout_dates(&self) -> Result<Vec<NaiveDate>> {
        let mut days: Vec<NaiveDate> = self
            .holdouts()?
            .into_iter()
            .flat_map(|used| used.sessions)
            .collect();
        days.sort_unstable();
        days.dedup();
        Ok(days)
    }

    /// Record that `used` was graded on these held-out dates. Later attempts
    /// by another strategy are refused, accepted or not.
    pub(super) fn lock_library(&self) -> Result<crate::lock::AdvisoryLock> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.root)?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(self.root.join("library.lock"))?;
        lock.lock_exclusive()?;
        Ok(crate::lock::AdvisoryLock::new(lock))
    }

    pub(crate) fn record_holdout(&self, used: HoldoutUse) -> Result<()> {
        let _lock = self.lock_library()?;
        let mut uses = self.holdouts()?;
        if uses.contains(&used) {
            return Ok(());
        }
        uses.push(used);
        let bytes = serde_json::to_vec_pretty(&HoldoutLog { version: 1, uses })?;
        let tmp = write_temp(&self.root, "holdouts.json", &bytes)?;
        fs::rename(&tmp, self.root.join("holdouts.json"))?;
        fs::File::open(&self.root)?.sync_all()?;
        Ok(())
    }

    fn holdouts(&self) -> Result<Vec<HoldoutUse>> {
        let path = self.root.join("holdouts.json");
        match fs::symlink_metadata(&path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(_) => return Err("strategy_holdouts_unreadable".into()),
        }
        let log: HoldoutLog = serde_json::from_slice(
            &crate::read_bounded(&path, MAX_HOLDOUTS_BYTES)
                .map_err(|_| "strategy_holdouts_unreadable")?,
        )
        .map_err(|_| "strategy_holdouts_invalid")?;
        if log.version != 1 {
            return Err("strategy_holdouts_invalid".into());
        }
        Ok(log.uses)
    }

    pub(crate) fn save_review(&self, review: &review::EntryReview) -> Result<()> {
        let dir = self.dir("reviews")?;
        let name = format!("{}.json", review.source_sha256);
        let bytes = artifact_bytes(review)?;
        let tmp = write_temp(&dir, &name, &bytes)?;
        fs::rename(tmp, dir.join(&name))?;
        fs::File::open(&dir)?.sync_all()?;
        Ok(())
    }

    /// A replay for this build may replace an older build's acceptance under
    /// the same strategy id. A repeat on the current build keeps the first report.
    /// Requires a current passing `review` bound to `accepted.source_sha256`.
    pub(crate) fn register(
        &self,
        accepted: &Accepted<'_>,
        review: &review::EntryReview,
        author: Author,
        now: i64,
    ) -> Result<Registration> {
        if !review.is_current(&accepted.source_sha256) {
            return Err("strategy_review_required".into());
        }
        let id = strategy_id(&accepted.source_sha256, &accepted.params)?;
        let entries = self.dir("entries")?;
        let _lock = self.lock_library()?;
        let (previous, replace) = match self.get(&id) {
            Ok(entry) => {
                let exists = entry.is_some();
                (entry, exists)
            }
            Err(error) => {
                let legacy =
                    crate::read_bounded(&entries.join(format!("{id}.json")), MAX_ENTRY_BYTES)
                        .ok()
                        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                        .is_some_and(|entry| {
                            entry["entry_version"] == 2
                                && entry["strategy_id"] == id
                                && entry["source_sha256"] == accepted.source_sha256
                                && entry["params"] == accepted.params
                        });
                if !legacy {
                    return Err(error);
                }
                if let Some(reason) = build_mismatch(&serde_json::from_slice(accepted.report)?) {
                    return Err(reason.into());
                }
                (None, true)
            }
        };
        if let Some(entry) = &previous
            && (self.entry_build_mismatch(entry)?.is_none()
                || build_mismatch(&serde_json::from_slice(accepted.report)?).is_some())
            && entry.review.is_current(&entry.source_sha256)
        {
            return Ok(Registration {
                entry: entry.clone(),
                status: RegistrationStatus::AlreadyRegistered,
            });
        }
        let sources = self.dir("sources")?;
        let reports = self.dir("reports")?;
        write_new(
            &sources,
            &format!("{}.luau", accepted.source_sha256),
            accepted.source,
        )?;
        write_new(
            &reports,
            &format!("{}.json", accepted.report_sha256),
            accepted.report,
        )?;
        self.save_review(review)?;
        let entry = Entry {
            entry_version: ENTRY_VERSION,
            strategy_id: id.clone(),
            abi: super::strategy::ABI.into(),
            source_sha256: accepted.source_sha256.clone(),
            params: accepted.params.clone(),
            author,
            report_sha256: accepted.report_sha256.clone(),
            summary: accepted.summary.clone(),
            tape_dates: accepted.tape_dates.clone(),
            acceptance: EntryAcceptance {
                verdict: "accepted".into(),
                thresholds: accepted.thresholds.clone(),
            },
            metadata: accepted.metadata.clone(),
            review: review.clone(),
            registered_at_ms: now,
        };
        // The entry is the commit point: its sources and report exist first.
        let name = format!("{id}.json");
        let bytes = artifact_bytes(&entry)?;
        let status = if replace {
            let temporary = write_temp(&entries, &name, &bytes)?;
            fs::rename(temporary, entries.join(&name))?;
            fs::File::open(&entries)?.sync_all()?;
            RegistrationStatus::Reaccepted
        } else {
            write_new(&entries, &name, &bytes)?;
            RegistrationStatus::Registered
        };
        Ok(Registration {
            entry: self.get(&id)?.ok_or("strategy_library_entry_invalid")?,
            status,
        })
    }

    pub(crate) fn entry_build_mismatch(&self, entry: &Entry) -> Result<Option<&'static str>> {
        self.report(entry).map(|report| build_mismatch(&report))
    }

    pub(crate) fn entry_review_mismatch(&self, entry: &Entry) -> Result<Option<&'static str>> {
        if !entry.review.is_current(&entry.source_sha256) {
            return Ok(Some("strategy_review_changed"));
        }
        let source = self.source(entry)?;
        if review::luau_static_check(&source).is_err() {
            return Ok(Some("strategy_review_unsafe"));
        }
        Ok(None)
    }

    /// Read and verify one entry, its source and its report.
    pub(crate) fn get(&self, id: &str) -> Result<Option<Entry>> {
        if !nivra_core::hash::is_sha256_hex(id) {
            return Err("strategy_id_invalid".into());
        }
        let path = self.root.join("entries").join(format!("{id}.json"));
        if !path.exists() {
            return Ok(None);
        }
        let invalid = || "strategy_library_entry_invalid";
        let entry: Entry = serde_json::from_slice(
            &crate::read_bounded(&path, MAX_ENTRY_BYTES).map_err(|_| invalid())?,
        )
        .map_err(|_| invalid())?;
        if entry.entry_version != ENTRY_VERSION
            || entry.strategy_id != id
            || strategy_id(&entry.source_sha256, &entry.params)? != id
            || digest(&self.source(&entry)?) != entry.source_sha256
            || entry.review.verdict != "safe"
            || entry.review.source_sha256 != entry.source_sha256
            || !self.report_verifies(&entry)
        {
            return Err(invalid().into());
        }
        Ok(Some(entry))
    }

    /// The exact source bytes an entry runs.
    pub(crate) fn source(&self, entry: &Entry) -> Result<Vec<u8>> {
        self.source_bytes(&entry.source_sha256)
    }

    /// The content-addressed source named by `source_sha256`.
    pub(crate) fn source_bytes(&self, source_sha256: &str) -> Result<Vec<u8>> {
        let path = self
            .root
            .join("sources")
            .join(format!("{source_sha256}.luau"));
        Ok(crate::read_bounded(&path, MAX_SOURCE_BYTES)
            .map_err(|_| "strategy_library_source_unreadable")?)
    }

    /// The accepted replay report an entry names, checked against its hash.
    pub(crate) fn report(&self, entry: &Entry) -> Result<Value> {
        let path = self
            .root
            .join("reports")
            .join(format!("{}.json", entry.report_sha256));
        let bytes = crate::read_bounded(&path, 32 * 1024 * 1024)
            .map_err(|_| "strategy_library_report_unreadable")?;
        if digest(&bytes) != entry.report_sha256 {
            return Err("strategy_library_entry_invalid".into());
        }
        Ok(serde_json::from_slice(&bytes).map_err(|_| "strategy_library_entry_invalid")?)
    }

    /// The named report hashes to its digest and names exactly the metadata
    /// the entry claims, so an entry cannot state more than its report
    /// proves.
    fn report_verifies(&self, entry: &Entry) -> bool {
        self.report(entry).is_ok_and(|report| {
            acceptance::metadata_of(&report).is_ok_and(|metadata| metadata == entry.metadata)
        })
    }

    /// Every entry, verified. Any invalid entry fails the whole read.
    pub(crate) fn entries(&self) -> Result<Vec<Entry>> {
        let dir = self.root.join("entries");
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut entries = Vec::new();
        for item in fs::read_dir(dir)? {
            let name = item?.file_name();
            let name = name.to_str().ok_or("strategy_library_entry_invalid")?;
            // Temporary names start with a dot and are never entries.
            if name.starts_with('.') {
                continue;
            }
            let id = name
                .strip_suffix(".json")
                .ok_or("strategy_library_entry_invalid")?;
            entries.push(self.get(id)?.ok_or("strategy_library_entry_invalid")?);
        }
        Ok(entries)
    }

    fn controls(&self) -> Result<Vec<ControlRecord>> {
        let path = self.root.join("controls.json");
        if !path.exists() {
            return Ok(Vec::new());
        }
        let log: ControlLog = serde_json::from_slice(
            &crate::read_bounded(&path, MAX_CONTROLS_BYTES)
                .map_err(|_| "strategy_controls_unreadable")?,
        )
        .map_err(|_| "strategy_controls_invalid")?;
        if log.version != 1 {
            return Err("strategy_controls_invalid".into());
        }
        Ok(log.controls)
    }

    /// Every lane choice recorded at or after `since_ms`, oldest first, keeping
    /// the newest `limit`. The fold above keeps only the effective one; the
    /// lanes' rotation evidence needs the session's whole sequence.
    pub(crate) fn lane_selections_since(
        &self,
        since_ms: i64,
        limit: usize,
    ) -> Result<Vec<LaneSelection>> {
        let mut selections: Vec<LaneSelection> = self
            .controls()?
            .iter()
            .filter(|record| record.at_ms >= since_ms)
            .filter_map(ControlRecord::lane_selection)
            .collect();
        let skip = selections.len().saturating_sub(limit);
        Ok(selections.split_off(skip))
    }

    pub(crate) fn choice_revision(&self) -> Result<ChoiceRevision> {
        let identity = |name| {
            FileStamp::of(&self.root.join(name)).map_err(|_| "strategy_choice_revision_unavailable")
        };
        Ok(ChoiceRevision([
            identity("controls.json")?,
            identity("entries")?,
            identity(options::ENTRIES)?,
            identity(qualification::FILE)?,
        ]))
    }

    /// The library as the owner sees it, every lane choice included.
    pub(crate) fn resolve(&self) -> Result<Resolved> {
        Ok(resolve(
            self.entries()?,
            &self.controls()?,
            None,
            self.rungs()?.eligible(SleeveId::CashIntraday, None),
        ))
    }

    /// The library as `policy`'s executor sees it. The options sleeve has no
    /// versions here, only the lane's choice, so an entry the cash sleeve
    /// cannot read never stops it.
    pub(crate) fn resolve_for(&self, policy: &choice::ChoicePolicy) -> Result<Resolved> {
        let digest = Some(policy.policy_sha256.as_str());
        Ok(match policy.sleeve {
            SleeveId::CashIntraday => resolve(
                self.entries()?,
                &self.controls()?,
                digest,
                self.rungs()?.eligible(SleeveId::CashIntraday, None),
            ),
            SleeveId::Options => Resolved {
                lane_selection: latest_choice(
                    &self.controls()?,
                    SleeveId::Options,
                    policy.slot,
                    digest,
                ),
                ..Resolved::default()
            },
            SleeveId::CashSwing => Resolved {
                lane_selection: latest_choice(&self.controls()?, SleeveId::CashSwing, None, digest),
                ..Resolved::default()
            },
        })
    }

    /// Append one control under the library lock. Earlier records are kept
    /// byte for byte; the file is replaced atomically.
    pub(crate) fn append(&self, record: ControlRecord) -> Result<()> {
        let _lock = self.lock_library()?;
        let mut controls = self.controls()?;
        controls.push(record);
        let bytes = serde_json::to_vec_pretty(&ControlLog {
            version: 1,
            controls,
        })?;
        let tmp = write_temp(&self.root, "controls.json", &bytes)?;
        fs::rename(&tmp, self.root.join("controls.json"))?;
        fs::File::open(&self.root)?.sync_all()?;
        Ok(())
    }

    /// Validate a lane choice for `policy.sleeve` without recording it: an
    /// accepted id of that sleeve, or `fallback:<name>` for a fallback configured
    /// for that sleeve; `None` runs no strategy. Disabled or unknown ids are
    /// refused; owner pins and disables still win, and any runnable accepted
    /// version wins over a fallback. The desk lane checks the choice with the
    /// tool, then records it once its turn ends ok.
    pub(crate) fn check_lane_choice(
        &self,
        strategy_id: Option<&str>,
        policy: &choice::ChoicePolicy,
    ) -> Result<Checked> {
        let fallback = &policy.fallback;
        let resolved = match policy.sleeve {
            SleeveId::CashIntraday => self.resolve()?,
            SleeveId::Options | SleeveId::CashSwing => Resolved::default(),
        };
        let strategy_id = match strategy_id {
            Some(id) if choice::is_fallback(id) => {
                let name = &id[reference::FALLBACK_PREFIX.len()..];
                if !fallback.iter().any(|f| f == name) {
                    return Err("strategy_fallback_not_configured".into());
                }
                let reference = reference::action(name).ok_or("strategy_fallback_invalid")?;
                if !reference.is_reviewed() {
                    return Err("strategy_review_unsafe".into());
                }
                Some(id.to_owned())
            }
            Some(id) if policy.sleeve == SleeveId::Options => {
                Some(self.runnable_options(id, policy.slot)??.strategy_id)
            }
            Some(id) if policy.sleeve == SleeveId::CashSwing => {
                Some(self.runnable_swing(id)??.strategy_id)
            }
            Some(id) => {
                let full = find(&resolved, id)?;
                if resolved.disabled.contains(&full) {
                    return Err("strategy_disabled".into());
                }
                if !resolved.qualified.contains(&full) {
                    return Err("strategy_not_qualified".into());
                }
                let entry = resolved
                    .entries
                    .iter()
                    .find(|e| e.strategy_id == full)
                    .ok_or("strategy_not_found")?;
                if let Some(reason) = self.entry_build_mismatch(entry)? {
                    return Err(reason.into());
                }
                if let Some(reason) = self.entry_review_mismatch(entry)? {
                    return Err(reason.into());
                }
                Some(full)
            }
            None => None,
        };
        Ok(Checked {
            strategy_id,
            resolved,
        })
    }

    /// Record the desk lane's strategy choice for `policy.sleeve` (`None` to
    /// run no strategy).
    pub(crate) fn select_by_lane(
        &self,
        strategy_id: Option<&str>,
        policy: &choice::ChoicePolicy,
        reason: &str,
        turn_id: Option<&str>,
        now: i64,
    ) -> Result<Resolved> {
        let checked = self.check_lane_choice(strategy_id, policy)?;
        self.append(ControlRecord {
            at_ms: now,
            control: Control::LaneSelect {
                sleeve: policy.sleeve,
                slot: policy.slot,
                strategy_id: checked.strategy_id,
                reason: reason.to_owned(),
                turn_id: turn_id.map(str::to_owned),
                policy_sha256: Some(policy.policy_sha256.clone()),
            },
        })?;
        self.resolve_for(policy)
    }

    fn dir(&self, name: &str) -> Result<PathBuf> {
        let dir = self.root.join(name);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        Ok(dir)
    }
}

fn write_temp(dir: &Path, name: &str, bytes: &[u8]) -> Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let tmp = dir.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(tmp)
}

/// Write `bytes` as `dir/name` unless that name exists. A hard link never
/// replaces a file, so concurrent writers converge on the first one. Returns
/// whether this call created it.
pub(crate) fn write_new(dir: &Path, name: &str, bytes: &[u8]) -> Result<bool> {
    let tmp = write_temp(dir, name, bytes)?;
    let linked = fs::hard_link(&tmp, dir.join(name));
    fs::remove_file(&tmp)?;
    let created = match linked {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(error) => return Err(error.into()),
    };
    fs::File::open(dir)?.sync_all()?;
    Ok(created)
}

#[derive(clap::Subcommand)]
pub enum Command {
    /// List registered strategies and which one is active.
    List,
    /// Print one entry with its status.
    Show { strategy_id: String },
    /// Make this version active until unpinned: a cash intraday version,
    /// or a swing version, which then runs whatever its qualification rung.
    Pin { strategy_id: String },
    /// Clear the pin; the newest eligible version becomes active.
    Unpin {
        /// Clear the swing sleeve's pin instead; the lane's choice of an
        /// eligible version runs again.
        #[arg(long)]
        swing: bool,
    },
    /// Make this version ineligible.
    Disable { strategy_id: String },
    /// Make a disabled version eligible again.
    Enable { strategy_id: String },
    /// Disable the active version and pin an earlier one (default: the
    /// eligible version registered just before it).
    Rollback {
        #[arg(long)]
        to: Option<String>,
    },
}

fn listing(resolved: &Resolved, entry: &Entry) -> Value {
    json!({
        "strategy_id": entry.strategy_id,
        "status": resolved.status(&entry.strategy_id),
        "pinned": resolved.pinned.as_deref() == Some(entry.strategy_id.as_str()),
        "source_sha256": entry.source_sha256,
        "report_sha256": entry.report_sha256,
        "registered_at_ms": entry.registered_at_ms,
        "author": entry.author,
        "trades": entry.summary["trades"],
        "net_pnl": entry.summary["net_pnl"],
        "worst_drawdown": entry.summary["worst_drawdown"],
        "tape_dates": entry.tape_dates,
        "metadata": {
            "kind": entry.metadata.kind,
            "mandate": entry.metadata.mandate,
            "signal_horizon": entry.metadata.signal_horizon,
            "modes": entry.metadata.modes,
        },
        "review": {
            "verdict": entry.review.verdict,
            "model": entry.review.model,
            "source_sha256": entry.review.source_sha256,
        },
    })
}

/// A full id, or a unique prefix of at least 8 characters.
fn find(resolved: &Resolved, id: &str) -> Result<String> {
    if id.len() < 8 {
        return Err("strategy_id_invalid".into());
    }
    let mut found = resolved
        .entries
        .iter()
        .filter(|e| e.strategy_id.starts_with(id));
    match (found.next(), found.next()) {
        (Some(entry), None) => Ok(entry.strategy_id.clone()),
        (None, _) => Err("strategy_not_found".into()),
        (Some(_), Some(_)) => Err("strategy_id_ambiguous".into()),
    }
}

pub(crate) fn run(library: &Library, command: Command, now: i64) -> Result<Value> {
    let resolved = library.resolve()?;
    let control = match command {
        Command::List => {
            return Ok(json!({
                "status": "strategy_library",
                "active": resolved.active,
                "pinned": resolved.pinned,
                "swing_pinned": pinned(&library.controls()?, SleeveId::CashSwing),
                "lane_selection": resolved.lane_selection,
                "strategies": resolved.entries.iter().rev()
                    .map(|e| listing(&resolved, e)).collect::<Vec<_>>(),
                "paper_only": true,
            }));
        }
        Command::Show { strategy_id } => {
            let id = find(&resolved, &strategy_id)?;
            let entry = resolved
                .entries
                .iter()
                .find(|e| e.strategy_id == id)
                .ok_or("strategy_not_found")?;
            return Ok(json!({
                "status": resolved.status(&id),
                "pinned": resolved.pinned.as_deref() == Some(id.as_str()),
                "entry": entry,
                "paper_only": true,
            }));
        }
        Command::Pin { strategy_id } => {
            let (sleeve, id) = match find(&resolved, &strategy_id) {
                Ok(id) => (SleeveId::CashIntraday, id),
                Err(error) if error.to_string() == "strategy_not_found" => {
                    let entry = library
                        .swing_by_id(&strategy_id)?
                        .map_err(|reason| -> Box<dyn std::error::Error> { reason.into() })?;
                    (SleeveId::CashSwing, entry.strategy_id)
                }
                Err(error) => return Err(error),
            };
            if resolved.disabled.contains(&id) {
                return Err("strategy_disabled".into());
            }
            Control::Pin {
                sleeve,
                strategy_id: id,
            }
        }
        Command::Unpin { swing } => Control::Unpin {
            sleeve: if swing {
                SleeveId::CashSwing
            } else {
                SleeveId::CashIntraday
            },
        },
        Command::Disable { strategy_id } => Control::Disable {
            strategy_id: find(&resolved, &strategy_id)?,
        },
        Command::Enable { strategy_id } => Control::Enable {
            strategy_id: find(&resolved, &strategy_id)?,
        },
        Command::Rollback { to } => {
            let from = resolved.active.clone().ok_or("strategy_none_active")?;
            let to = match to {
                Some(to) => find(&resolved, &to)?,
                None => resolved
                    .previous()
                    .ok_or("strategy_rollback_no_previous")?
                    .strategy_id
                    .clone(),
            };
            if to == from || resolved.disabled.contains(&to) {
                return Err("strategy_rollback_target_invalid".into());
            }
            Control::Rollback { from, to }
        }
    };
    library.append(ControlRecord {
        at_ms: now,
        control: control.clone(),
    })?;
    let resolved = library.resolve()?;
    Ok(json!({
        "status": "strategy_control_recorded",
        "control": control,
        "active": resolved.active,
        "pinned": resolved.pinned,
        "swing_pinned": pinned(&library.controls()?, SleeveId::CashSwing),
        "paper_only": true,
    }))
}

/// `nivra strategy --config PAPER_CONFIG <command>`. Reads and writes only
/// the library; never opens a book, a broker or a credential.
pub fn entry(config: &Path, command: Command) -> ExitCode {
    let result = (|| -> Result<Value> {
        let c = Config::read(config)?;
        c.validate()?;
        run(&Library::at(root(&c)?), command, super::millis())
    })();
    match result {
        Ok(value) => {
            println!("{value}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("strategy_refused: {}", super::failure_code(error.as_ref()));
            ExitCode::FAILURE
        }
    }
}
