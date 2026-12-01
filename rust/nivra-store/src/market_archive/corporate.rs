//! The recorded corporate actions an ingestion writes and every read applies.
//!
//! An action is evidence: an ex-date, the kind and the rule the source stated,
//! the source itself and the SHA-256 of the payload it came from. No reader
//! derives a ratio from prices, and a conflicting payload for an already
//! recorded instrument, ex-date and kind is refused rather than replaced.
use super::Result;
use chrono::NaiveDate;
use nivra_core::corporate::{
    ActionKind, AppliedActions, PriceBasis, RecordedAction, Rule, ShareRatio,
};
use postgres::GenericClient;
use serde::Serialize;
use std::collections::BTreeSet;

pub const MAX_SOURCE_BYTES: usize = 256;

/// One action an ingestion wants recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CorporateActionRow {
    pub instrument_key: String,
    pub ex_date: NaiveDate,
    pub kind: ActionKind,
    pub ratio: Option<ShareRatio>,
    pub amount_paise: Option<i64>,
    pub source: String,
    pub payload_sha256: [u8; 32],
    pub recorded_ms: i64,
}

impl CorporateActionRow {
    /// The action a read applies, once the row states one kind and one rule.
    pub fn action(&self) -> Result<RecordedAction> {
        let rule = match (self.kind, self.ratio, self.amount_paise) {
            (ActionKind::Split | ActionKind::Bonus, Some(ratio), None) => Rule::Shares(ratio),
            (ActionKind::Dividend, None, Some(paise)) => Rule::Cash { paise },
            _ => return Err("corporate_action_rule_mismatch".into()),
        };
        Ok(RecordedAction::new(
            self.instrument_key.clone(),
            self.ex_date,
            self.kind,
            rule,
        )?)
    }

    fn validate(&self) -> Result<()> {
        self.action()?;
        if let Some(ratio) = self.ratio
            && (i32::try_from(ratio.before).is_err() || i32::try_from(ratio.after).is_err())
        {
            return Err("corporate_action_ratio_invalid".into());
        }
        if self.source.is_empty()
            || self.source.len() > MAX_SOURCE_BYTES
            || self.source.chars().any(char::is_control)
        {
            return Err("corporate_action_source_invalid".into());
        }
        if self.recorded_ms < 0 {
            return Err("corporate_action_recorded_ms_invalid".into());
        }
        Ok(())
    }
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct CorporateActionImport {
    /// New rows this import recorded.
    pub inserted: usize,
    /// Rows an earlier import had already recorded with identical evidence.
    pub verified: usize,
}

fn kind_code(kind: ActionKind) -> i16 {
    match kind {
        ActionKind::Split => 1,
        ActionKind::Bonus => 2,
        ActionKind::Dividend => 3,
    }
}

fn kind_from_code(code: i16) -> Result<ActionKind> {
    match code {
        1 => Ok(ActionKind::Split),
        2 => Ok(ActionKind::Bonus),
        3 => Ok(ActionKind::Dividend),
        _ => Err("corporate_action_kind_invalid".into()),
    }
}

/// Record each action once. A repeat import of identical evidence is verified;
/// a different rule, source or payload hash for a recorded action is refused.
pub fn import_corporate_actions(
    db: &mut super::ArchiveClient,
    rows: &[CorporateActionRow],
) -> Result<CorporateActionImport> {
    let mut seen = BTreeSet::new();
    for row in rows {
        row.validate()?;
        if !seen.insert((row.instrument_key.clone(), row.ex_date, row.kind)) {
            return Err("corporate_action_duplicate".into());
        }
    }
    let mut summary = CorporateActionImport::default();
    let mut tx = db.transaction()?;
    for row in rows {
        super::writer::insert_instruments(&mut tx, &[&row.instrument_key])?;
        let instrument: i32 = tx
            .query_one(
                "SELECT id FROM instruments WHERE key = $1",
                &[&row.instrument_key],
            )?
            .get(0);
        let (before, after) = match row.ratio {
            Some(ratio) => (
                Some(i32::try_from(ratio.before).map_err(|_| "corporate_action_ratio_invalid")?),
                Some(i32::try_from(ratio.after).map_err(|_| "corporate_action_ratio_invalid")?),
            ),
            None => (None, None),
        };
        let hash = row.payload_sha256.as_slice();
        let inserted = tx.query_opt(
            "INSERT INTO corporate_actions
                (instrument_id, ex_date, kind, ratio_before, ratio_after, amount_paise,
                 source, payload_sha256, recorded_ms)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             ON CONFLICT (instrument_id, ex_date, kind) DO NOTHING
             RETURNING instrument_id",
            &[
                &instrument,
                &row.ex_date,
                &kind_code(row.kind),
                &before,
                &after,
                &row.amount_paise,
                &row.source,
                &hash,
                &row.recorded_ms,
            ],
        )?;
        if inserted.is_some() {
            summary.inserted += 1;
            continue;
        }
        // A concurrent or earlier import owns this key. It may stay only when
        // the evidence it recorded is identical, byte for byte.
        let existing = tx.query_one(
            "SELECT ratio_before, ratio_after, amount_paise, source, payload_sha256
             FROM corporate_actions
             WHERE instrument_id = $1 AND ex_date = $2 AND kind = $3",
            &[&instrument, &row.ex_date, &kind_code(row.kind)],
        )?;
        let existing_hash: &[u8] = existing.get(4);
        if existing.get::<_, Option<i32>>(0) != before
            || existing.get::<_, Option<i32>>(1) != after
            || existing.get::<_, Option<i64>>(2) != row.amount_paise
            || existing.get::<_, String>(3) != row.source
            || existing_hash != hash
        {
            return Err("corporate_action_conflict".into());
        }
        summary.verified += 1;
    }
    tx.commit()?;
    Ok(summary)
}

/// One recorded action as the archive holds it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RecordedCorporateAction {
    pub instrument_key: String,
    pub ex_date: NaiveDate,
    pub kind: ActionKind,
    pub ratio: Option<ShareRatio>,
    pub amount_paise: Option<i64>,
    pub source: String,
    pub payload_sha256: String,
}

impl From<&CorporateActionRow> for RecordedCorporateAction {
    fn from(row: &CorporateActionRow) -> Self {
        Self {
            instrument_key: row.instrument_key.clone(),
            ex_date: row.ex_date,
            kind: row.kind,
            ratio: row.ratio,
            amount_paise: row.amount_paise,
            source: row.source.clone(),
            payload_sha256: row
                .payload_sha256
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        }
    }
}

impl RecordedCorporateAction {
    pub fn action(&self) -> Result<RecordedAction> {
        let row = CorporateActionRow {
            instrument_key: self.instrument_key.clone(),
            ex_date: self.ex_date,
            kind: self.kind,
            ratio: self.ratio,
            amount_paise: self.amount_paise,
            source: self.source.clone(),
            payload_sha256: [0; 32],
            recorded_ms: 0,
        };
        row.action()
    }
}

/// Recorded actions whose ex-date falls in `from ..= to`, for the named keys.
pub fn corporate_actions<C: GenericClient>(
    db: &mut C,
    keys: &[&str],
    from: NaiveDate,
    to: NaiveDate,
) -> Result<Vec<RecordedCorporateAction>> {
    if keys.is_empty() || from > to {
        return Ok(Vec::new());
    }
    db.query(
        "SELECT i.key, a.ex_date, a.kind, a.ratio_before, a.ratio_after, a.amount_paise,
                    a.source, a.payload_sha256
             FROM corporate_actions a JOIN instruments i ON i.id = a.instrument_id
             WHERE i.key = ANY($1) AND a.ex_date BETWEEN $2 AND $3
             ORDER BY i.key, a.ex_date, a.kind",
        &[&keys, &from, &to],
    )?
    .into_iter()
    .map(|row| -> Result<_> {
        let ratio = match (row.get::<_, Option<i32>>(3), row.get::<_, Option<i32>>(4)) {
            (Some(before), Some(after)) => Some(
                ShareRatio::new(
                    u32::try_from(before).map_err(|_| "corporate_action_ratio_invalid")?,
                    u32::try_from(after).map_err(|_| "corporate_action_ratio_invalid")?,
                )
                .map_err(|_| "corporate_action_ratio_invalid")?,
            ),
            _ => None,
        };
        Ok(RecordedCorporateAction {
            instrument_key: row.get(0),
            ex_date: row.get(1),
            kind: kind_from_code(row.get(2))?,
            ratio,
            amount_paise: row.get(5),
            source: row.get(6),
            payload_sha256: row
                .get::<_, &[u8]>(7)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        })
    })
    .collect::<Result<Vec<_>>>()
}

/// The price basis a read reports: what it applied, and the identity of the
/// source rows before any restatement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AppliedBasis {
    pub price_basis: PriceBasis,
    pub corporate_actions: AppliedActions,
    pub source_sha256: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(text: &str) -> NaiveDate {
        text.parse().unwrap()
    }

    fn row(kind: ActionKind, ratio: Option<ShareRatio>, amount: Option<i64>) -> CorporateActionRow {
        CorporateActionRow {
            instrument_key: "NSE_EQ|SYNTHETIC".into(),
            ex_date: day("2026-02-10"),
            kind,
            ratio,
            amount_paise: amount,
            source: "NSE corporate actions 2026-02-05".into(),
            payload_sha256: [7; 32],
            recorded_ms: 1_770_000_000_000,
        }
    }

    #[test]
    fn a_row_states_one_kind_and_one_rule_and_nothing_is_inferred() {
        let split = row(
            ActionKind::Split,
            Some(ShareRatio::new(1, 2).unwrap()),
            None,
        );
        assert_eq!(
            split.action().unwrap().rule,
            Rule::Shares(ShareRatio::new(1, 2).unwrap())
        );
        let dividend = row(ActionKind::Dividend, None, Some(2_500));
        assert_eq!(dividend.action().unwrap().rule, Rule::Cash { paise: 2_500 });
        // A split with a cash amount, a dividend with a ratio and a split with
        // no ratio are all refused rather than completed by guesswork.
        for invalid in [
            row(
                ActionKind::Split,
                Some(ShareRatio::new(1, 2).unwrap()),
                Some(100),
            ),
            row(
                ActionKind::Dividend,
                Some(ShareRatio::new(1, 2).unwrap()),
                None,
            ),
            row(ActionKind::Bonus, None, None),
        ] {
            assert_eq!(
                invalid.action().unwrap_err().to_string(),
                "corporate_action_rule_mismatch"
            );
        }
        let mut no_source = row(
            ActionKind::Split,
            Some(ShareRatio::new(1, 2).unwrap()),
            None,
        );
        no_source.source = String::new();
        assert_eq!(
            no_source.validate().unwrap_err().to_string(),
            "corporate_action_source_invalid"
        );
    }
}
