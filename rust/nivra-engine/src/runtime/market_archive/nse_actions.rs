//! NSE corporate-action CSV to reviewed action rows.
//!
//! NSE's corporate-action download names each action in a free-text PURPOSE
//! ("Bonus 3:2", "Face Value Split (Sub-Division) - From Rs 10/- Per Share To
//! Rs 2/- Per Share") with its EX-DATE. This module reads the splits, bonuses
//! and consolidations from it and writes them as rows of the reviewed
//! corporate-action file, so they pass the same validation, hashing and
//! conflict rules as a hand-reviewed file. Every other purpose is counted and
//! skipped. A split or bonus whose ratio cannot be read refuses the file.
use super::{Path, Result};
use chrono::NaiveDate;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// What a conversion produced and what it left out.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Converted {
    /// Rows in the reviewed corporate-action file format.
    pub actions: Vec<Value>,
    /// Rows whose purpose is not a split, bonus or consolidation.
    pub skipped_purposes: usize,
    /// Symbols with a share action and no ISIN in the file or the securities list.
    pub unmapped: BTreeSet<String>,
}

fn headers(reader: &mut csv::Reader<&[u8]>) -> Result<Vec<String>> {
    Ok(reader
        .headers()
        .map_err(|_| "nse_action_file_invalid")?
        .iter()
        .map(|name| name.trim_start_matches('\u{feff}').trim().to_uppercase())
        .collect())
}

fn column(headers: &[String], names: &[&str]) -> Option<usize> {
    headers
        .iter()
        .position(|header| names.contains(&header.as_str()))
}

const SYMBOL: &[&str] = &["SYMBOL", "TCKRSYMB"];
const SERIES: &[&str] = &["SERIES", "SCTYSRS"];
const ISIN: &[&str] = &["ISIN", "ISIN NUMBER", "ISIN CODE"];

fn isin(text: &str) -> Option<String> {
    let text = text.trim();
    (text.len() == 12 && text.starts_with("IN") && text.bytes().all(|b| b.is_ascii_alphanumeric()))
        .then(|| text.to_owned())
}

/// Symbol and series to ISIN, from an NSE security list or bhavcopy.
pub(crate) fn securities(bytes: &[u8]) -> Result<BTreeMap<(String, String), String>> {
    let mut reader = csv::ReaderBuilder::new().flexible(true).from_reader(bytes);
    let headers = headers(&mut reader)?;
    let (Some(symbol), Some(series), Some(code)) = (
        column(&headers, SYMBOL),
        column(&headers, SERIES),
        column(&headers, ISIN),
    ) else {
        return Err("nse_securities_columns_missing".into());
    };
    let mut map = BTreeMap::new();
    for record in reader.records() {
        let record = record.map_err(|_| "nse_securities_file_invalid")?;
        let field = |index: usize| record.get(index).unwrap_or("").trim().to_owned();
        if let Some(code) = isin(&field(code)) {
            map.insert((field(symbol), field(series)), code);
        }
    }
    Ok(map)
}

/// The first decimal number in `text`, in hundredths.
fn hundredths(text: &str) -> Option<u64> {
    let start = text.find(|c: char| c.is_ascii_digit())?;
    let rest = &text[start..];
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(rest.len());
    let number = rest[..end].trim_end_matches('.');
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    if fraction.len() > 2 {
        return None;
    }
    let whole: u64 = whole.parse().ok()?;
    let fraction: u64 = format!("{fraction:0<2}").parse().ok()?;
    whole.checked_mul(100)?.checked_add(fraction)
}

fn reduced(before: u64, after: u64) -> Option<(u32, u32)> {
    let (mut a, mut b) = (before, after);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    if a == 0 || before == after {
        return None;
    }
    Some((
        u32::try_from(before / a).ok()?,
        u32::try_from(after / a).ok()?,
    ))
}

/// "bonus 3:2" states three new shares for every two held: two became five.
fn bonus(purpose: &str) -> Option<(u32, u32)> {
    let rest = &purpose[purpose.find("bonus")? + "bonus".len()..];
    let colon = rest.find(':')?;
    let new: u64 = rest[..colon].trim().rsplit(' ').next()?.parse().ok()?;
    let held: u64 = rest[colon + 1..]
        .trim_start()
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()?;
    reduced(held, held.checked_add(new)?)
}

/// A face value change from `from` to `to`: `to` shares' worth of face value
/// becomes `from`, so a split from 10 to 2 turns one share into five.
fn face_value(purpose: &str) -> Option<(u32, u32)> {
    let from = purpose.find("from ").or_else(|| purpose.find("frm "))?;
    let rest = &purpose[from..];
    let to = rest.find(" to ")?;
    let old = hundredths(&rest[..to])?;
    let new = hundredths(&rest[to + " to ".len()..])?;
    reduced(new, old)
}

fn date(text: &str) -> Result<NaiveDate> {
    let text = text.trim();
    ["%d-%b-%Y", "%d-%B-%Y", "%Y-%m-%d", "%d/%m/%Y"]
        .iter()
        .find_map(|format| NaiveDate::parse_from_str(text, format).ok())
        .ok_or_else(|| "corporate_action_date_invalid".into())
}

fn source(purpose: &str) -> String {
    let mut text = format!("NSE corporate actions: {purpose}");
    while text.len() > nivra_store::market_archive::MAX_SOURCE_BYTES {
        text.pop();
    }
    text
}

/// Convert one NSE corporate-action CSV. `securities` maps a symbol and series
/// to an ISIN when the file carries no ISIN column.
pub(crate) fn convert(
    bytes: &[u8],
    securities: Option<&BTreeMap<(String, String), String>>,
) -> Result<Converted> {
    let mut reader = csv::ReaderBuilder::new().flexible(true).from_reader(bytes);
    let headers = headers(&mut reader)?;
    let (Some(symbol), Some(purpose), Some(ex_date)) = (
        column(&headers, SYMBOL),
        column(&headers, &["PURPOSE", "SUBJECT"]),
        column(&headers, &["EX-DATE", "EX DATE", "EXDATE"]),
    ) else {
        return Err("nse_action_columns_missing".into());
    };
    let series = column(&headers, SERIES);
    let code = column(&headers, ISIN);
    if code.is_none() && securities.is_none() {
        return Err("nse_action_isin_source_missing".into());
    }
    let mut converted = Converted::default();
    let mut seen = BTreeSet::new();
    for record in reader.records() {
        let record = record.map_err(|_| "nse_action_file_invalid")?;
        let field = |index: usize| record.get(index).unwrap_or("").trim();
        let text = field(purpose)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let lower = text.to_lowercase();
        let mut found = Vec::new();
        if lower.contains("bonus") {
            found.push((
                "bonus",
                bonus(&lower).ok_or("nse_action_purpose_unrecognised")?,
            ));
        }
        if ["split", "sub-division", "sub division", "consolidat"]
            .iter()
            .any(|word| lower.contains(word))
        {
            found.push((
                "split",
                face_value(&lower).ok_or("nse_action_purpose_unrecognised")?,
            ));
        }
        if found.is_empty() {
            converted.skipped_purposes += 1;
            continue;
        }
        let ticker = field(symbol).to_owned();
        let key = code.and_then(|index| isin(field(index))).or_else(|| {
            let series = series.map_or("", |index| field(index)).to_owned();
            securities?.get(&(ticker.clone(), series)).cloned()
        });
        let Some(key) = key else {
            converted.unmapped.insert(ticker);
            continue;
        };
        let day = date(field(ex_date))?;
        for (kind, (before, after)) in found {
            // NSE lists one action once per series; the same ISIN repeats.
            if !seen.insert((key.clone(), day, kind)) {
                continue;
            }
            converted.actions.push(json!({
                "instrument_key": format!("NSE_EQ|{key}"),
                "ex_date": day.to_string(),
                "kind": kind,
                "shares_before": before,
                "shares_after": after,
                "source": source(&text),
            }));
        }
    }
    Ok(converted)
}

/// Read both files, bounded, and convert.
pub(crate) fn read(file: &Path, securities_file: Option<&Path>) -> Result<Converted> {
    let bytes = crate::read_bounded(file, super::corporate::MAX_FILE_BYTES)
        .map_err(|_| "nse_action_file_unreadable")?;
    let securities = securities_file
        .map(|path| {
            crate::read_bounded(path, 64 * 1024 * 1024)
                .map_err(|_| "nse_securities_file_unreadable".into())
                .and_then(|bytes| securities(&bytes))
        })
        .transpose()?;
    convert(&bytes, securities.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACTIONS: &str = "\u{feff}\"SYMBOL\",\"COMPANY NAME\",\"SERIES\",\"PURPOSE\",\"FACE VALUE\",\"EX-DATE\",\"RECORD DATE\"
\"AAA\",\"Synthetic A Limited\",\"EQ\",\"Bonus 1:1\",\"5\",\"04-Nov-2026\",\"04-Nov-2026\"
\"BBB\",\"Synthetic B Limited\",\"EQ\",\"Bonus  3:2\",\"10\",\"13-Nov-2026\",\"13-Nov-2026\"
\"BBB\",\"Synthetic B Limited\",\"BE\",\"Bonus 3:2\",\"10\",\"13-Nov-2026\",\"13-Nov-2026\"
\"CCC\",\"Synthetic C Limited\",\"EQ\",\"Face Value Split (Sub-Division) - From Rs 10/- Per Share To Rs 2/- Per Share\",\"10\",\"20-Oct-2026\",\"20-Oct-2026\"
\"DDD\",\"Synthetic D Limited\",\"EQ\",\"Face Value Split (Sub-Division) - From Re 1/- Per Share To Re 0.50/- Per Share\",\"1\",\"21-Oct-2026\",\"21-Oct-2026\"
\"EEE\",\"Synthetic E Limited\",\"EQ\",\"Dividend - Rs 2.50 Per Share\",\"10\",\"22-Oct-2026\",\"22-Oct-2026\"
\"FFF\",\"Synthetic F Limited\",\"EQ\",\"Bonus 1:1\",\"10\",\"23-Oct-2026\",\"23-Oct-2026\"
";

    const SECURITIES: &str = "TckrSymb,SctySrs,ISIN
AAA,EQ,INE000000001
BBB,EQ,INE000000002
BBB,BE,INE000000002
CCC,EQ,INE000000003
DDD,EQ,INE000000004
EEE,EQ,INE000000005
";

    #[test]
    fn nse_splits_and_bonuses_become_reviewed_rows_that_import_parses() {
        assert_eq!(
            convert(ACTIONS.as_bytes(), None).unwrap_err().to_string(),
            "nse_action_isin_source_missing"
        );
        let securities = securities(SECURITIES.as_bytes()).unwrap();
        let converted = convert(ACTIONS.as_bytes(), Some(&securities)).unwrap();
        assert_eq!(converted.skipped_purposes, 1);
        assert_eq!(converted.unmapped, BTreeSet::from(["FFF".to_owned()]));
        let rows: Vec<_> = converted
            .actions
            .iter()
            .map(|row| {
                (
                    row["instrument_key"].as_str().unwrap(),
                    row["ex_date"].as_str().unwrap(),
                    row["kind"].as_str().unwrap(),
                    row["shares_before"].as_u64().unwrap(),
                    row["shares_after"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("NSE_EQ|INE000000001", "2026-11-04", "bonus", 1, 2),
                // Three new for every two held, listed once per series.
                ("NSE_EQ|INE000000002", "2026-11-13", "bonus", 2, 5),
                ("NSE_EQ|INE000000003", "2026-10-20", "split", 1, 5),
                ("NSE_EQ|INE000000004", "2026-10-21", "split", 1, 2),
            ]
        );
        assert_eq!(
            converted.actions[1]["source"],
            "NSE corporate actions: Bonus 3:2"
        );
        // The rows are the reviewed file format, validated and hashed by the
        // same parser as a hand-written file.
        let parsed = super::super::corporate::parse(
            &serde_json::to_vec(&converted.actions).unwrap(),
            1_790_000_000_000,
        )
        .unwrap();
        assert_eq!(parsed.len(), 4);

        // An ISIN column needs no securities list, and a share action whose
        // ratio cannot be read refuses the file instead of guessing.
        let with_isin = "SYMBOL,ISIN,PURPOSE,EX-DATE\nAAA,INE000000001,Bonus 1:1,2026-11-04\n";
        assert_eq!(
            convert(with_isin.as_bytes(), None).unwrap().actions.len(),
            1
        );
        let unreadable = "SYMBOL,ISIN,PURPOSE,EX-DATE\nAAA,INE000000001,Bonus issue,2026-11-04\n";
        assert_eq!(
            convert(unreadable.as_bytes(), None)
                .unwrap_err()
                .to_string(),
            "nse_action_purpose_unrecognised"
        );
        let undated = "SYMBOL,ISIN,PURPOSE,EX-DATE\nAAA,INE000000001,Bonus 1:1,-\n";
        assert_eq!(
            convert(undated.as_bytes(), None).unwrap_err().to_string(),
            "corporate_action_date_invalid"
        );
    }
}
