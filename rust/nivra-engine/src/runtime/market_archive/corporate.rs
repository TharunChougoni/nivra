//! Reviewed corporate-action ingestion.
//!
//! A file states one dated action per row: the instrument, the ex-date, the
//! kind, the rule the source stated, and the source itself. A row that names
//! no date, no ratio or no source is refused, so a replay never receives an
//! action the operator did not record. The payload's own SHA-256 is stored with
//! it, and a later file that contradicts a recorded action is refused.
use super::{Path, Result, open};
use chrono::NaiveDate;
use nivra_core::corporate::{ActionKind, AppliedActions, ShareRatio};
use nivra_store::market_archive::{ArchiveClient, CorporateActionRow, import_corporate_actions};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

/// One reviewed file stays small; an action is a few hundred bytes.
pub(crate) const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_ACTIONS: usize = 20_000;
const FIELDS: [&str; 7] = [
    "instrument_key",
    "ex_date",
    "kind",
    "shares_before",
    "shares_after",
    "amount_paise",
    "source",
];

pub(super) fn now_ms() -> Result<i64> {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| "corporate_action_clock_invalid")?;
    i64::try_from(elapsed.as_millis()).map_err(|_| "corporate_action_clock_invalid".into())
}

fn text<'a>(
    object: &'a serde_json::Map<String, Value>,
    field: &str,
    code: &'static str,
) -> Result<&'a str> {
    object
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| code.into())
}

fn integer(
    object: &serde_json::Map<String, Value>,
    field: &str,
    missing: &'static str,
    invalid: &'static str,
) -> Result<i64> {
    let value = object.get(field).ok_or(missing)?;
    value
        .as_i64()
        .filter(|value| *value > 0)
        .ok_or_else(|| invalid.into())
}

/// The canonical hash of one ingested row. Keys are sorted, so the same row in
/// any field order hashes identically and a re-import can verify it.
fn payload_sha256(value: &Value) -> Result<[u8; 32]> {
    let bytes = serde_json::to_vec(value).map_err(|_| "corporate_action_row_invalid")?;
    Ok(Sha256::digest(bytes).into())
}

fn row(value: &Value, recorded_ms: i64) -> Result<CorporateActionRow> {
    let object = value.as_object().ok_or("corporate_action_row_invalid")?;
    if object.keys().any(|field| !FIELDS.contains(&field.as_str())) {
        return Err("corporate_action_row_invalid".into());
    }
    let instrument_key = text(
        object,
        "instrument_key",
        "corporate_action_instrument_missing",
    )?;
    let ex_date = text(object, "ex_date", "corporate_action_date_missing")?;
    let ex_date = NaiveDate::parse_from_str(ex_date, "%Y-%m-%d")
        .map_err(|_| "corporate_action_date_invalid")?;
    let kind = match object.get("kind").and_then(Value::as_str) {
        Some("split") => ActionKind::Split,
        Some("bonus") => ActionKind::Bonus,
        Some("dividend") => ActionKind::Dividend,
        _ => return Err("corporate_action_kind_invalid".into()),
    };
    let source = text(object, "source", "corporate_action_source_missing")?.to_owned();
    let (ratio, amount_paise) = if kind.restates_shares() {
        if object.contains_key("amount_paise") {
            return Err("corporate_action_rule_mismatch".into());
        }
        let before = integer(
            object,
            "shares_before",
            "corporate_action_ratio_missing",
            "corporate_action_ratio_invalid",
        )?;
        let after = integer(
            object,
            "shares_after",
            "corporate_action_ratio_missing",
            "corporate_action_ratio_invalid",
        )?;
        let before = u32::try_from(before).map_err(|_| "corporate_action_ratio_invalid")?;
        let after = u32::try_from(after).map_err(|_| "corporate_action_ratio_invalid")?;
        (Some(ShareRatio::new(before, after)?), None)
    } else {
        if object.contains_key("shares_before") || object.contains_key("shares_after") {
            return Err("corporate_action_rule_mismatch".into());
        }
        let paise = integer(
            object,
            "amount_paise",
            "corporate_action_amount_missing",
            "corporate_action_amount_invalid",
        )?;
        (None, Some(paise))
    };
    let recorded = CorporateActionRow {
        instrument_key: instrument_key.to_owned(),
        ex_date,
        kind,
        ratio,
        amount_paise,
        source,
        payload_sha256: payload_sha256(value)?,
        recorded_ms,
    };
    // The same constructor a read uses, so an empty key or a mismatched rule
    // fails here rather than at the archive boundary.
    recorded.action()?;
    Ok(recorded)
}

/// Parse one reviewed file. Every row names its own date, rule and source.
pub(crate) fn parse(bytes: &[u8], recorded_ms: i64) -> Result<Vec<CorporateActionRow>> {
    let value: Value =
        serde_json::from_slice(bytes).map_err(|_| "corporate_action_file_invalid")?;
    let values = value.as_array().ok_or("corporate_action_file_invalid")?;
    if values.is_empty() {
        return Err("corporate_action_file_empty".into());
    }
    if values.len() > MAX_ACTIONS {
        return Err("corporate_action_file_invalid".into());
    }
    let mut seen = BTreeSet::new();
    let mut rows = Vec::with_capacity(values.len());
    for value in values {
        let row = row(value, recorded_ms)?;
        if !seen.insert((row.instrument_key.clone(), row.ex_date, row.kind)) {
            return Err("corporate_action_duplicate".into());
        }
        rows.push(row);
    }
    Ok(rows)
}

/// Merge one read's applied actions into a report-wide summary. The kind order
/// is fixed, so two reports over one window name the same actions.
pub(crate) fn merge_applied(into: &mut AppliedActions, from: &AppliedActions) {
    const KIND_ORDER: [&str; 3] = ["split", "bonus", "dividend"];
    into.count += from.count;
    into.ex_dates.extend(from.ex_dates.iter().copied());
    into.ex_dates.sort_unstable();
    into.ex_dates.dedup();
    for kind in &from.kinds {
        if !into.kinds.contains(kind) {
            into.kinds.push(kind.clone());
        }
    }
    into.kinds.sort_by_key(|kind| {
        KIND_ORDER
            .iter()
            .position(|known| known == kind)
            .unwrap_or(KIND_ORDER.len())
    });
}

#[derive(Debug, Serialize)]
pub(crate) struct Summary {
    pub inserted: usize,
    pub verified: usize,
    pub instruments: usize,
    pub actions: AppliedActions,
}

/// Record every parsed action in the archive.
pub(crate) fn import(db: &mut ArchiveClient, rows: &[CorporateActionRow]) -> Result<Summary> {
    let recorded = import_corporate_actions(db, rows)?;
    let actions = rows
        .iter()
        .map(nivra_store::market_archive::CorporateActionRow::action)
        .collect::<Result<Vec<_>>>()?;
    Ok(Summary {
        inserted: recorded.inserted,
        verified: recorded.verified,
        instruments: rows
            .iter()
            .map(|row| row.instrument_key.as_str())
            .collect::<BTreeSet<_>>()
            .len(),
        actions: AppliedActions::of(&actions),
    })
}

/// Read and record one reviewed file, applying the idempotent schema upgrade.
pub(crate) fn read_and_import(config: &super::Config, file: &Path) -> Result<Summary> {
    let bytes = crate::read_bounded(file, MAX_FILE_BYTES)
        .map_err(|_| "corporate_action_file_unreadable")?;
    let rows = parse(&bytes, now_ms()?)?;
    let mut db = open(config)?;
    nivra_store::market_archive::init(&mut db)?;
    import(&mut db, &rows)
}
