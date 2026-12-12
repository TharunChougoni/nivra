//! Accepted options strategies: `strategy_actions_luau_v1` versions whose
//! option candle backtest passed [`option_backtest_accepted`]. They sit
//! beside the cash entries and share the content-addressed sources, reports
//! and reviews:
//!
//! ```text
//! options-entries/<strategy_id>.json   one accepted options version
//! ```
//!
//! A registered version is a candidate in shadow. The nightly scoreboard
//! replays it on its slot of each recorded session, and once it has the
//! configured clean shadow sessions it is eligible for that slot. The desk
//! lane selects an eligible one with `strategy_select(sleeve: "options")`; the
//! options executor then runs it in place of a configured reference. An owner
//! disable refuses it. Paper only.
use super::{
    Author, Library, MAX_ENTRY_BYTES, RegistrationStatus, artifact_bytes, digest, disabled,
    review::{self, EntryReview},
    strategy_id, write_new,
};
use crate::runtime::Result;
use nivra_core::book::{SessionSlot, SleeveId};
use nivra_core::qualification::Rung;
use nivra_research::option_backtest::{Metrics, Report};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;

const OPTIONS_ENTRY_VERSION: u32 = 2;
/// The directory each accepted options version is published in.
pub(crate) const ENTRIES: &str = "options-entries";

/// What an options backtest must show on both spreads before its strategy may
/// be selected.
pub(crate) const MIN_TRADES: u64 = 20;
pub(crate) const MIN_SESSIONS: usize = 200;
pub(crate) const MAX_DRAWDOWN_BPS: u64 = 3_000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct OptionAcceptance {
    pub passed: bool,
    /// Every failed rule, `<spread>_<rule>`; empty when it passed.
    pub reasons: Vec<String>,
}

/// The options acceptance gate: at least `MIN_SESSIONS` sessions run, and on
/// the normal and the doubled spread a positive net P&L, at least
/// `MIN_TRADES` trades, no strategy failures and a drawdown no deeper than
/// `MAX_DRAWDOWN_BPS`.
pub(crate) fn option_backtest_accepted(report: &Report) -> OptionAcceptance {
    let mut reasons = Vec::new();
    if report.sessions.run < MIN_SESSIONS {
        reasons.push(format!(
            "sessions_run_below_{MIN_SESSIONS}: {}",
            report.sessions.run
        ));
    }
    for (name, m) in [
        ("normal_spread", &report.normal_spread),
        ("double_spread", &report.double_spread),
    ] {
        reasons.extend(spread_reasons(m).into_iter().map(|r| format!("{name}_{r}")));
    }
    OptionAcceptance {
        passed: reasons.is_empty(),
        reasons,
    }
}

fn spread_reasons(m: &Metrics) -> Vec<String> {
    let mut reasons = Vec::new();
    if m.net_pnl <= nivra_core::finance::Amount::ZERO {
        reasons.push(format!("net_pnl_not_positive: {}", m.net_pnl));
    }
    if m.trades < MIN_TRADES {
        reasons.push(format!("trades_below_{MIN_TRADES}: {}", m.trades));
    }
    if !m.strategy_failures.is_empty() {
        let failures: u64 = m.strategy_failures.values().sum();
        reasons.push(format!("strategy_failures: {failures}"));
    }
    if m.max_drawdown_bps > MAX_DRAWDOWN_BPS {
        reasons.push(format!(
            "max_drawdown_bps_above_{MAX_DRAWDOWN_BPS}: {}",
            m.max_drawdown_bps
        ));
    }
    reasons
}

/// One accepted options version, bound to the session slot its backtest proved.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OptionsEntry {
    pub entry_version: u32,
    /// The session slot (`open`, `midday`, `afternoon`) this entry passed for.
    pub slot: SessionSlot,
    /// The same id a cash version of this source and params would carry.
    pub strategy_id: String,
    pub source_sha256: String,
    pub params: Value,
    pub author: Author,
    /// The accepted backtest, content-addressed under `reports/`.
    pub report_sha256: String,
    /// The release, window and both spreads' metrics, without trade logs.
    pub summary: Value,
    pub review: EntryReview,
    pub registered_at_ms: i64,
}

/// One spread's metrics without its trade log.
pub(crate) fn metrics(m: &Metrics) -> Result<Value> {
    let mut value = serde_json::to_value(m)?;
    if let Some(object) = value.as_object_mut() {
        object.remove("trade_log");
    }
    Ok(value)
}

/// The backtest summary an entry keeps.
fn summary(report: &Report) -> Result<Value> {
    Ok(json!({
        "release": report.release,
        "slot": report.slot,
        "from": report.from,
        "to": report.to,
        "capital": report.capital,
        "sessions": report.sessions,
        "normal_spread": metrics(&report.normal_spread)?,
        "double_spread": metrics(&report.double_spread)?,
    }))
}

fn entry_file_name(slot: SessionSlot, id: &str) -> String {
    format!("{}-{id}.json", slot.as_str())
}

/// The options library split by whether each entry loads.
#[derive(Debug, Default)]
pub(crate) struct OptionsRoster {
    pub entries: Vec<OptionsEntry>,
    pub broken: Vec<BrokenOptionsEntry>,
}

/// An options version whose entry, source or report cannot be read or no
/// longer verifies. It is never selectable; qualification scores it
/// inconclusive, so repeated failures retire it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BrokenOptionsEntry {
    pub slot: SessionSlot,
    pub strategy_id: String,
    /// None when the entry file itself cannot be read.
    pub registered_at_ms: Option<i64>,
    pub code: String,
}

fn parse_entry_file_name(name: &str) -> Option<(SessionSlot, &str)> {
    let stem = name.strip_suffix(".json")?;
    let (slot, id) = stem.split_once('-')?;
    let slot = slot.parse::<SessionSlot>().ok()?;
    Some((slot, id))
}

impl Library {
    /// Register an options backtest that passed the gate for its session slot.
    /// A repeat of the same slot, source and params keeps the first entry.
    pub(crate) fn register_options(
        &self,
        source: &[u8],
        params: &Value,
        report: &Report,
        author: Author,
        now: i64,
    ) -> Result<(OptionsEntry, RegistrationStatus)> {
        if !option_backtest_accepted(report).passed {
            return Err("option_backtest_not_accepted".into());
        }
        let slot = report.slot.ok_or("option_backtest_slot_required")?.slot;
        let source_sha256 = digest(source);
        let review =
            review::review_source(source, self.cached_review(&source_sha256).as_ref(), now)
                .map_err(|_| "strategy_review_unsafe")?;
        let id = strategy_id(&source_sha256, params)?;
        let _lock = self.lock_library()?;
        if let Some(entry) = self.options_entry_for_slot(slot, &id)? {
            return Ok((entry, RegistrationStatus::AlreadyRegistered));
        }
        let report_bytes = artifact_bytes(report)?;
        let report_sha256 = digest(&report_bytes);
        write_new(
            &self.dir("sources")?,
            &format!("{source_sha256}.luau"),
            source,
        )?;
        write_new(
            &self.dir("reports")?,
            &format!("{report_sha256}.json"),
            &report_bytes,
        )?;
        self.save_review(&review)?;
        let entry = OptionsEntry {
            entry_version: OPTIONS_ENTRY_VERSION,
            slot,
            strategy_id: id.clone(),
            source_sha256,
            params: params.clone(),
            author,
            report_sha256,
            summary: summary(report)?,
            review,
            registered_at_ms: now,
        };
        // The entry is the commit point: its source and report exist first.
        let created = write_new(
            &self.dir(ENTRIES)?,
            &entry_file_name(slot, &id),
            &artifact_bytes(&entry)?,
        )?;
        let entry = self
            .options_entry_for_slot(slot, &id)?
            .ok_or("strategy_library_entry_invalid")?;
        let status = if created {
            RegistrationStatus::Registered
        } else {
            RegistrationStatus::AlreadyRegistered
        };
        Ok((entry, status))
    }

    /// Read and verify one slot-bound options entry against its source and report.
    pub(crate) fn options_entry_for_slot(
        &self,
        slot: SessionSlot,
        id: &str,
    ) -> Result<Option<OptionsEntry>> {
        let Some(entry) = self.read_options_entry(slot, id)? else {
            return Ok(None);
        };
        self.verify_options_entry(&entry, slot, id)?;
        Ok(Some(entry))
    }

    /// Parse one slot-bound options entry file without checking what it names.
    fn read_options_entry(&self, slot: SessionSlot, id: &str) -> Result<Option<OptionsEntry>> {
        if !nivra_core::hash::is_sha256_hex(id) {
            return Err("strategy_id_invalid".into());
        }
        let path = self.root.join(ENTRIES).join(entry_file_name(slot, id));
        if !path.exists() {
            return Ok(None);
        }
        let invalid = || "strategy_library_entry_invalid";
        let entry: OptionsEntry = serde_json::from_slice(
            &crate::read_bounded(&path, MAX_ENTRY_BYTES).map_err(|_| invalid())?,
        )
        .map_err(|_| invalid())?;
        Ok(Some(entry))
    }

    /// Check a parsed options entry against its file name, source, review
    /// and report.
    fn verify_options_entry(
        &self,
        entry: &OptionsEntry,
        slot: SessionSlot,
        id: &str,
    ) -> Result<()> {
        let invalid = || "strategy_library_entry_invalid";
        let report_ok = crate::read_bounded(
            &self
                .root
                .join("reports")
                .join(format!("{}.json", entry.report_sha256)),
            32 * 1024 * 1024,
        )
        .is_ok_and(|bytes| digest(&bytes) == entry.report_sha256);
        if entry.entry_version != OPTIONS_ENTRY_VERSION
            || entry.slot != slot
            || entry.strategy_id != id
            || strategy_id(&entry.source_sha256, &entry.params)? != id
            || digest(&self.source_bytes(&entry.source_sha256)?) != entry.source_sha256
            || entry.review.verdict != "safe"
            || entry.review.source_sha256 != entry.source_sha256
            || !report_ok
        {
            return Err(invalid().into());
        }
        Ok(())
    }

    /// Every slot-bound options entry that loads, oldest registration first.
    pub(crate) fn options_entries(&self) -> Result<Vec<OptionsEntry>> {
        Ok(self.options_roster()?.entries)
    }

    /// Every slot-bound options entry, oldest registration first, split into
    /// those that load and those that do not. Pre-slot v1 files without a
    /// `<slot>-` prefix are ignored. One entry whose file, source or report
    /// cannot be read or verified is set aside with its own failure code; the
    /// rest still load.
    pub(crate) fn options_roster(&self) -> Result<OptionsRoster> {
        let dir = self.root.join(ENTRIES);
        let mut roster = OptionsRoster::default();
        if !dir.exists() {
            return Ok(roster);
        }
        for item in fs::read_dir(dir)? {
            let name = item?.file_name();
            let name = name.to_str().ok_or("strategy_library_entry_invalid")?;
            if name.starts_with('.') {
                continue;
            }
            let Some((slot, id)) = parse_entry_file_name(name) else {
                // Pre-slot v1 entries (`<sha>.json`) lost acceptance when
                // SessionSlot joined acceptance identity; ignore them cleanly.
                continue;
            };
            let broken = |registered_at_ms, error: Box<dyn std::error::Error>| BrokenOptionsEntry {
                slot,
                strategy_id: id.to_owned(),
                registered_at_ms,
                code: crate::runtime::failure_code(error.as_ref()),
            };
            match self.read_options_entry(slot, id) {
                Ok(Some(entry)) => match self.verify_options_entry(&entry, slot, id) {
                    Ok(()) => roster.entries.push(entry),
                    Err(error) => roster
                        .broken
                        .push(broken(Some(entry.registered_at_ms), error)),
                },
                // Removed between the listing and the read.
                Ok(None) => {}
                Err(error) => roster.broken.push(broken(None, error)),
            }
        }
        roster.entries.sort_by(|a, b| {
            (a.registered_at_ms, a.slot.as_str(), &a.strategy_id).cmp(&(
                b.registered_at_ms,
                b.slot.as_str(),
                &b.strategy_id,
            ))
        });
        Ok(roster)
    }

    /// The options entries the lane may select now, newest first: eligible
    /// for their slot, not disabled and still passing review. When `slot` is
    /// given, only entries proved for that session slot are returned.
    pub(crate) fn selectable_options(
        &self,
        slot: Option<SessionSlot>,
    ) -> Result<Vec<OptionsEntry>> {
        let rungs = self.rungs()?;
        let mut selectable = Vec::new();
        for entry in self.options_entries()?.into_iter().rev() {
            if slot.is_some_and(|want| entry.slot != want)
                || rungs.rung(&entry.strategy_id, SleeveId::Options, Some(entry.slot))
                    != Rung::Eligible
            {
                continue;
            }
            if self.options_refusal(&entry)?.is_none() {
                selectable.push(entry);
            }
        }
        Ok(selectable)
    }

    /// The options entry `id` (or a unique prefix of eight or more
    /// characters) names for `slot` (or any slot when `None`), when it can run
    /// here: not disabled, eligible for its slot and still passing the
    /// current review. The inner
    /// error is the refusal code.
    pub(crate) fn runnable_options(
        &self,
        id: &str,
        slot: Option<SessionSlot>,
    ) -> Result<std::result::Result<OptionsEntry, &'static str>> {
        if id.len() < 8 {
            return Ok(Err("strategy_id_invalid"));
        }
        let entries = self.options_entries()?;
        let mut found = entries
            .iter()
            .filter(|e| slot.is_none_or(|want| e.slot == want) && e.strategy_id.starts_with(id));
        let entry = match (found.next(), found.next()) {
            (Some(entry), None) => entry.clone(),
            (None, _) => return Ok(Err("strategy_not_found")),
            (Some(_), Some(_)) => return Ok(Err("strategy_id_ambiguous")),
        };
        if let Some(reason) = self.options_refusal(&entry)? {
            return Ok(Err(reason));
        }
        if self
            .rungs()?
            .rung(&entry.strategy_id, SleeveId::Options, Some(entry.slot))
            != Rung::Eligible
        {
            return Ok(Err("strategy_not_qualified"));
        }
        Ok(Ok(entry))
    }

    /// Why `entry` cannot run here whatever its rung: the owner disabled it,
    /// or its review no longer holds for this build.
    pub(crate) fn options_refusal(&self, entry: &OptionsEntry) -> Result<Option<&'static str>> {
        if disabled(&self.controls()?).contains(&entry.strategy_id) {
            return Ok(Some("strategy_disabled"));
        }
        if !entry.review.is_current(&entry.source_sha256) {
            return Ok(Some("strategy_review_changed"));
        }
        let source = self.source_bytes(&entry.source_sha256)?;
        Ok(review::luau_static_check(&source)
            .is_err()
            .then_some("strategy_review_unsafe"))
    }
}
