//! Accepted CNC swing strategies: `archive_bars_luau_v1` daily strategies
//! that qualified on official daily bars. Stored beside cash-intraday and
//! options entries under the shared content-addressed library:
//!
//! ```text
//! swing-entries/<strategy_id>.json   one accepted CNC swing version
//! ```
//!
//! Paper only.

use super::{
    Author, Library, MAX_ENTRY_BYTES, RegistrationStatus, artifact_bytes, digest, disabled,
    review::{self, EntryReview},
    strategy_id, write_new,
};
use crate::runtime::Result;
use chrono::NaiveDate;
use nivra_core::book::SleeveId;
use nivra_core::qualification::Rung;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;

const SWING_ENTRY_VERSION: u32 = 1;
pub(crate) const ENTRIES: &str = "swing-entries";

/// One accepted `archive_bars_luau_v1` CNC swing strategy.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SwingEntry {
    pub entry_version: u32,
    pub strategy_id: String,
    pub abi: String,
    pub source_sha256: String,
    pub params: Value,
    /// Fixed anchor date from which nightly adjusted replay runs to `basis_date`.
    pub anchor_date: NaiveDate,
    pub author: Author,
    pub report_sha256: String,
    pub summary: Value,
    pub review: EntryReview,
    pub registered_at_ms: i64,
}

impl Library {
    /// Register an accepted `archive_bars_luau_v1` CNC swing strategy.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn register_swing(
        &self,
        source: &[u8],
        params: &Value,
        anchor_date: NaiveDate,
        report_bytes: &[u8],
        summary: Value,
        author: Author,
        now: i64,
    ) -> Result<(SwingEntry, RegistrationStatus)> {
        if !params.is_object() {
            return Err("swing_params_invalid".into());
        }
        let source_sha256 = digest(source);
        let review = review::review_bar_source(
            source,
            &params.to_string(),
            self.cached_review(&source_sha256).as_ref(),
            now,
        )
        .map_err(|_| "strategy_review_unsafe")?;
        let id = strategy_id(&source_sha256, params)?;
        let _lock = self.lock_library()?;
        if let Some(entry) = self.swing_entry(&id)? {
            return Ok((entry, RegistrationStatus::AlreadyRegistered));
        }
        let report_sha256 = digest(report_bytes);
        write_new(
            &self.dir("sources")?,
            &format!("{source_sha256}.luau"),
            source,
        )?;
        write_new(
            &self.dir("reports")?,
            &format!("{report_sha256}.json"),
            report_bytes,
        )?;
        self.save_review(&review)?;
        let entry = SwingEntry {
            entry_version: SWING_ENTRY_VERSION,
            strategy_id: id.clone(),
            abi: nivra_research::archive_bars::ABI.into(),
            source_sha256,
            params: params.clone(),
            anchor_date,
            author,
            report_sha256,
            summary,
            review,
            registered_at_ms: now,
        };
        let created = write_new(
            &self.dir(ENTRIES)?,
            &format!("{id}.json"),
            &artifact_bytes(&entry)?,
        )?;
        let entry = self
            .swing_entry(&id)?
            .ok_or("strategy_library_entry_invalid")?;
        let status = if created {
            RegistrationStatus::Registered
        } else {
            RegistrationStatus::AlreadyRegistered
        };
        Ok((entry, status))
    }

    /// Read and verify one swing entry against its source and report.
    pub(crate) fn swing_entry(&self, id: &str) -> Result<Option<SwingEntry>> {
        if !nivra_core::hash::is_sha256_hex(id) {
            return Err("strategy_id_invalid".into());
        }
        let path = self.root.join(ENTRIES).join(format!("{id}.json"));
        if !path.exists() {
            return Ok(None);
        }
        let invalid = || "strategy_library_entry_invalid";
        let entry: SwingEntry = serde_json::from_slice(
            &crate::read_bounded(&path, MAX_ENTRY_BYTES).map_err(|_| invalid())?,
        )
        .map_err(|_| invalid())?;
        let report_ok = crate::read_bounded(
            &self
                .root
                .join("reports")
                .join(format!("{}.json", entry.report_sha256)),
            32 * 1024 * 1024,
        )
        .is_ok_and(|bytes| digest(&bytes) == entry.report_sha256);
        if entry.entry_version != SWING_ENTRY_VERSION
            || entry.strategy_id != id
            || entry.abi != nivra_research::archive_bars::ABI
            || strategy_id(&entry.source_sha256, &entry.params)? != id
            || digest(&self.source_bytes(&entry.source_sha256)?) != entry.source_sha256
            || entry.review.verdict != "safe"
            || entry.review.source_sha256 != entry.source_sha256
            || !report_ok
        {
            return Err(invalid().into());
        }
        Ok(Some(entry))
    }

    /// Every swing entry, oldest registration first.
    pub(crate) fn swing_entries(&self) -> Result<Vec<SwingEntry>> {
        let dir = self.root.join(ENTRIES);
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut entries = Vec::new();
        for item in fs::read_dir(dir)? {
            let name = item?.file_name();
            let name = name.to_str().ok_or("strategy_library_entry_invalid")?;
            if name.starts_with('.') {
                continue;
            }
            let id = name
                .strip_suffix(".json")
                .ok_or("strategy_library_entry_invalid")?;
            entries.push(
                self.swing_entry(id)?
                    .ok_or("strategy_library_entry_invalid")?,
            );
        }
        entries.sort_by(|a, b| {
            (a.registered_at_ms, &a.strategy_id).cmp(&(b.registered_at_ms, &b.strategy_id))
        });
        Ok(entries)
    }

    /// The swing entry `id` (or unique 8+ char prefix) when runnable here.
    pub(crate) fn runnable_swing(
        &self,
        id: &str,
    ) -> Result<std::result::Result<SwingEntry, &'static str>> {
        let entry = match self.swing_by_id(id)? {
            Ok(entry) => entry,
            Err(reason) => return Ok(Err(reason)),
        };
        if self
            .rungs()?
            .rung(&entry.strategy_id, SleeveId::CashSwing, None)
            != Rung::Eligible
        {
            return Ok(Err("strategy_not_qualified"));
        }
        Ok(Ok(entry))
    }

    /// The swing entry `id` (or unique 8+ char prefix) when it may run here
    /// whatever its rung, as an owner pin runs it.
    pub(crate) fn swing_by_id(
        &self,
        id: &str,
    ) -> Result<std::result::Result<SwingEntry, &'static str>> {
        if id.len() < 8 {
            return Ok(Err("strategy_id_invalid"));
        }
        let entries = self.swing_entries()?;
        let mut found = entries.iter().filter(|e| e.strategy_id.starts_with(id));
        let entry = match (found.next(), found.next()) {
            (Some(entry), None) => entry.clone(),
            (None, _) => return Ok(Err("strategy_not_found")),
            (Some(_), Some(_)) => return Ok(Err("strategy_id_ambiguous")),
        };
        if let Some(reason) = self.swing_refusal(&entry)? {
            return Ok(Err(reason));
        }
        Ok(Ok(entry))
    }

    /// The worst drawdown of `entry`'s holdout, in bps: from its summary, or
    /// for a version registered before the summary held it, from its kept
    /// holdout report. None when neither records one.
    pub(crate) fn swing_holdout_drawdown_bps(&self, entry: &SwingEntry) -> Option<u64> {
        let bps = |value: &Value| value.as_u64();
        bps(&entry.summary["holdout_max_drawdown_bps"]).or_else(|| {
            let path = self
                .root
                .join("reports")
                .join(format!("{}.json", entry.report_sha256));
            let report: Value =
                serde_json::from_slice(&crate::read_bounded(&path, 32 * 1024 * 1024).ok()?).ok()?;
            bps(&report["score"]["max_drawdown_bps"])
        })
    }

    /// Why `entry` cannot run here whatever its rung: the owner disabled it,
    /// or its review no longer holds for this build.
    pub(crate) fn swing_refusal(&self, entry: &SwingEntry) -> Result<Option<&'static str>> {
        if disabled(&self.controls()?).contains(&entry.strategy_id) {
            return Ok(Some("strategy_disabled"));
        }
        if !entry.review.is_current(&entry.source_sha256) {
            return Ok(Some("strategy_review_changed"));
        }
        let source = self.source_bytes(&entry.source_sha256)?;
        if review::review_bar_source(
            &source,
            &entry.params.to_string(),
            Some(&entry.review),
            entry.review.reviewed_at_ms,
        )
        .is_err()
        {
            return Ok(Some("strategy_review_unsafe"));
        }
        Ok(None)
    }
}
