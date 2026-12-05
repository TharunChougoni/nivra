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

#[cfg(test)]
mod tests {
    use super::*;
    use nivra_core::{
        corporate::{PriceBasis, RecordedAction, Rule, applied_for},
        execution::{Instrument, Portfolio, Quote},
        finance::{Amount, Price},
    };
    use std::collections::BTreeMap;

    #[derive(serde::Deserialize)]
    struct TapeDay {
        day: NaiveDate,
        at: String,
        bid_paise: i64,
        ask_paise: i64,
    }

    #[derive(serde::Deserialize)]
    struct Tape {
        instrument_key: String,
        symbol: String,
        tick: String,
        days: Vec<TapeDay>,
    }

    impl Tape {
        fn instrument(&self) -> Instrument {
            Instrument {
                etf: false,
                key: self.instrument_key.clone(),
                symbol: self.symbol.clone(),
                series: "EQ".into(),
                tick: Price::parse(&self.tick).unwrap(),
            }
        }
    }

    fn tape() -> Tape {
        serde_json::from_str(include_str!(
            "../../../../../fixtures/corporate-action-tape.json"
        ))
        .unwrap()
    }

    fn actions() -> Vec<RecordedAction> {
        parse(
            include_bytes!("../../../../../fixtures/corporate-actions-split.json"),
            1_770_000_000_000,
        )
        .unwrap()
        .iter()
        .map(|row| row.action().unwrap())
        .collect()
    }

    fn quote(day: &TapeDay, actions: &[RecordedAction]) -> Quote {
        let at = chrono::DateTime::parse_from_rfc3339(&day.at)
            .unwrap()
            .timestamp_millis();
        let price = |paise: i64| {
            Price::try_from(Amount::from_paise(
                nivra_core::corporate::adjust_paise(paise, day.day, actions).unwrap(),
            ))
            .unwrap()
        };
        Quote {
            bid: price(day.bid_paise),
            ask: price(day.ask_paise),
            bid_units: 100_000,
            deeper_bids: Vec::new(),
            ask_units: 100_000,
            source: at,
            receipt: at,
        }
    }

    /// The strategy buys on the first day and holds. The engine's own
    /// protection decides whether the position is sold.
    fn replay(tape: &Tape, actions: &[RecordedAction]) -> Portfolio {
        let instrument = tape.instrument();
        let mut book = Portfolio::new();
        book.costs = Some(crate::runtime::tests::test_costs());
        for (index, day) in tape.days.iter().enumerate() {
            let quote = quote(day, actions);
            let at = quote.receipt;
            let mut quotes = BTreeMap::new();
            quotes.insert(instrument.key.clone(), quote.clone());
            if index == 0 {
                assert!(book.enter(at, &instrument, &quote).unwrap());
            }
            book.apply_at(day.day, at, &quotes, &[]).unwrap();
        }
        book
    }

    #[test]
    fn a_recorded_split_keeps_a_held_replay_from_a_false_stop() {
        let tape = tape();
        let actions = actions();
        assert_eq!(actions.len(), 1);
        assert_eq!(
            actions[0].rule,
            Rule::Shares(ShareRatio::new(1, 2).unwrap())
        );

        // The source series halves on the ex-date. The engine compares the new
        // bid with the entry and sells on its 2% stop: a 50% loss that never
        // happened.
        let unadjusted = replay(&tape, &[]);
        assert_eq!(unadjusted.fills.len(), 2, "{:?}", unadjusted.fills);
        assert!(!unadjusted.fills[1].buy);
        // The stop sells at the bid less one adverse tick.
        assert_eq!(
            unadjusted.fills[1].price.amount(),
            Amount::from_paise(4_995)
        );
        assert!(unadjusted.positions.is_empty());

        // With the action recorded, the day before the ex-date is restated on
        // the post-split scale and protection sees continuity.
        let adjusted = replay(&tape, &actions);
        assert_eq!(adjusted.fills.len(), 1, "{:?}", adjusted.fills);
        assert!(adjusted.fills[0].buy);
        let held = adjusted.positions.get(&tape.instrument_key).unwrap();
        assert_eq!(held.entry.amount(), adjusted.fills[0].price.amount());
        // The ask is 50.05 on the restated scale and a buy rounds one tick
        // adversely, exactly as it would have without the split.
        assert_eq!(adjusted.fills[0].price.amount(), Amount::from_paise(5_010));
        // The held book keeps its value across the ex-date instead of losing
        // the 50% the source series appears to lose.
        assert!(adjusted.equity().unwrap() > Amount::parse("4900").unwrap());
        assert!(unadjusted.equity().unwrap() < Amount::parse("2600").unwrap());

        // A replay pinned to source prices across a recorded ex-date refuses
        // instead of running into the discontinuity.
        assert_eq!(
            applied_for(PriceBasis::Source, &actions).err(),
            Some("corporate_action_missing")
        );
        assert_eq!(
            applied_for(PriceBasis::RecordedActionAdjusted, &actions)
                .unwrap()
                .len(),
            1
        );

        // The same file refuses rows that name no date, no ratio or no source.
        for (body, code) in [
            (
                r#"[{"instrument_key":"NSE_EQ|A","kind":"split","shares_before":1,"shares_after":2,"source":"x"}]"#,
                "corporate_action_date_missing",
            ),
            (
                r#"[{"instrument_key":"NSE_EQ|A","ex_date":"2026-02-10","kind":"split","source":"x"}]"#,
                "corporate_action_ratio_missing",
            ),
            (
                r#"[{"instrument_key":"NSE_EQ|A","ex_date":"2026-02-10","kind":"split","shares_before":1,"shares_after":1,"source":"x"}]"#,
                "corporate_action_ratio_invalid",
            ),
            (
                r#"[{"instrument_key":"NSE_EQ|A","ex_date":"2026-02-10","kind":"dividend","amount_paise":2500}]"#,
                "corporate_action_source_missing",
            ),
            (
                r#"[{"instrument_key":"NSE_EQ|A","ex_date":"2026-02-10","kind":"split","shares_before":1,"shares_after":2,"amount_paise":100,"source":"x"}]"#,
                "corporate_action_rule_mismatch",
            ),
            (
                r#"[{"instrument_key":"NSE_EQ|A","ex_date":"2026-02-10","kind":"bonus","shares_before":1,"shares_after":2,"amount_paise":100,"source":"x"}]"#,
                "corporate_action_rule_mismatch",
            ),
            (
                r#"[{"instrument_key":"NSE_EQ|A","ex_date":"2026-02-10","kind":"dividend","shares_before":1,"shares_after":2,"source":"x"}]"#,
                "corporate_action_rule_mismatch",
            ),
            (
                r#"[{"instrument_key":"NSE_EQ|A","ex_date":"2026-02-10","kind":"bonus","shares_before":1,"shares_after":2,"source":"x","ratio":"1:2"}]"#,
                "corporate_action_row_invalid",
            ),
            (
                r#"[{"instrument_key":"NSE_EQ|A","ex_date":"2026-02-10","kind":"dividend","amount_paise":2500,"source":"x"},{"instrument_key":"NSE_EQ|A","ex_date":"2026-02-10","kind":"dividend","amount_paise":2500,"source":"x"}]"#,
                "corporate_action_duplicate",
            ),
            (r#"[]"#, "corporate_action_file_empty"),
            (r#"{}"#, "corporate_action_file_invalid"),
        ] {
            assert_eq!(
                parse(body.as_bytes(), 1).unwrap_err().to_string(),
                code,
                "{body}"
            );
        }
        // A dividend restates the daily bars before its ex-date through the
        // same recorded rule, so a cash payout is not read as a price drop.
        let daily: Vec<_> = [("2026-02-09", 10_000), ("2026-02-10", 9_985)]
            .into_iter()
            .map(|(day, close)| nivra_store::market_archive::DailyBar {
                key: "NSE_EQ|CORP-ACTION".into(),
                day: day.parse().unwrap(),
                open_paise: close,
                high_paise: close + 5,
                low_paise: close - 5,
                close_paise: close,
                volume: 1_000,
            })
            .collect();
        let dividend = parse(
            include_bytes!("../../../../../fixtures/corporate-actions-dividend.json"),
            1_770_000_000_000,
        )
        .unwrap();
        let read = nivra_store::market_archive::adjust_daily_bars(
            &daily,
            &[nivra_store::market_archive::RecordedCorporateAction::from(
                &dividend[0],
            )],
        )
        .unwrap();
        assert_eq!(read.bars[0].close_paise, 9_985);
        assert_eq!(read.bars[1].close_paise, 9_985);
        assert_eq!(
            read.basis.corporate_actions.kinds,
            vec!["dividend".to_owned()]
        );
        assert_eq!(read.basis.corporate_actions.count, 1);
        assert_eq!(
            read.basis.source_sha256,
            nivra_store::market_archive::daily_source_sha256(&daily)
        );

        // The same row parses into a rule and the payload's own hash.
        let rows = parse(
            include_bytes!("../../../../../fixtures/corporate-actions-split.json"),
            1_770_000_000_000,
        )
        .unwrap();
        assert_eq!(rows[0].payload_sha256.len(), 32);
        assert_ne!(rows[0].payload_sha256, [0; 32]);
        assert_eq!(rows[0].source, "NSE corporate actions 2026-02-05");
    }
}
