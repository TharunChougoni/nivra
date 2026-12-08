//! A closed session's quote tape in the paper capture format that
//! `strategy-lab export-features` and `replay-actions` read. Every event is an
//! original archived receipt with its original receipt time; nothing is
//! fetched, interpolated or filled forward.
use super::*;
use sha2::{Digest, Sha256};
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;

/// The session's original quote receipts, as `manifest.json` and
/// `events.jsonl` in the new directory `output`. With `keys`, only those
/// instruments' observations are kept, and receipts without one are left out.
pub(crate) fn quote_tape(
    c: &Config,
    keys: &BTreeSet<String>,
    output: &Path,
) -> std::result::Result<Value, String> {
    let instruments = session_universe(&c.directory, c.session)?;
    let db = open_quote_journal(&c.directory)?;
    fs::DirBuilder::new()
        .mode(0o700)
        .create(output)
        .map_err(|_| "quote_tape_output_unavailable".to_string())?;
    let written = write_tape(c, &db, &instruments, keys, output);
    if written.is_err() {
        // Only the directory created above; the book is never touched.
        let _ = fs::remove_dir_all(output);
    }
    written
}

fn write_tape(
    c: &Config,
    db: &Connection,
    instruments: &[Instrument],
    keys: &BTreeSet<String>,
    output: &Path,
) -> std::result::Result<Value, String> {
    let io = |_| "quote_tape_write_failed".to_string();
    let create = |name: &str| {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(output.join(name))
            .map_err(io)
    };
    let index = instruments
        .iter()
        .map(|instrument| (instrument.key.as_str(), instrument))
        .collect::<BTreeMap<_, _>>();
    let mut events = std::io::BufWriter::new(create("events.jsonl")?);
    let mut hash = Sha256::new();
    let mut statement = db
        .prepare(
            "SELECT at,receipt,body,event FROM ticks WHERE event IN ('wide_quotes','scanner_metadata') ORDER BY id",
        )
        .map_err(|_| "quote_tape_unavailable".to_string())?;
    let rows = statement
        .query_map([], quote_row)
        .map_err(|_| "quote_tape_unavailable".to_string())?;
    let (mut count, mut observations, mut max_gap_ms) = (0usize, 0usize, 0);
    let (mut first, mut last) = (None, None::<i64>);
    let mut seen = BTreeSet::new();
    for row in c.quote_source().rows(rows) {
        let (at, receipt, raw) = row?;
        let mut receipt = archived_receipt(&index, at, receipt, &raw, i64::MAX)?;
        if !keys.is_empty() {
            receipt
                .observations
                .retain(|row| row["key"].as_str().is_some_and(|key| keys.contains(key)));
        }
        if receipt.observations.is_empty() {
            continue;
        }
        if last.is_some_and(|prior| at <= prior) {
            return Err("quote_tape_chronology".into());
        }
        if let Some(prior) = last {
            max_gap_ms = max_gap_ms.max(at - prior);
        }
        first.get_or_insert(at);
        last = Some(at);
        for row in &receipt.observations {
            if let Some(key) = row["key"].as_str() {
                seen.insert(key.to_owned());
            }
        }
        observations += receipt.observations.len();
        count += 1;
        let line = format!(
            "{}\n",
            json!({"at":at,"available_at":receipt.receipt_ms,"kind":receipt.kind.as_str(),
                "observations":receipt.observations})
        );
        hash.update(line.as_bytes());
        events.write_all(line.as_bytes()).map_err(io)?;
    }
    if count == 0 {
        return Err("quote_tape_empty".into());
    }
    events
        .into_inner()
        .map_err(|_| "quote_tape_write_failed".to_string())?
        .sync_all()
        .map_err(io)?;
    let mut gaps = BTreeMap::new();
    let mut statement = db
        .prepare("SELECT body FROM ticks WHERE event=?1")
        .map_err(|_| "quote_tape_unavailable".to_string())?;
    let bodies = statement
        .query_map([super::super::wide::QUOTE_TAPE_GAP_EVENT], |row| {
            row.get::<_, Option<String>>(0)
        })
        .map_err(|_| "quote_tape_unavailable".to_string())?;
    for body in bodies {
        let body = body.map_err(|_| "quote_tape_unavailable".to_string())?;
        let reason = body
            .and_then(|body| serde_json::from_str::<Value>(&body).ok())
            .and_then(|body| body["reason"].as_str().map(str::to_owned))
            .unwrap_or_else(|| "unknown".into());
        *gaps.entry(reason).or_insert(0u64) += 1;
    }
    let missing: i64 = db
        .query_row(
            "SELECT count(*) FROM ticks WHERE event='archive_quote_gap'",
            [],
            |row| row.get(0),
        )
        .map_err(|_| "quote_tape_unavailable".to_string())?;
    if missing != 0 {
        gaps.insert("original_receipt_unavailable".into(), missing as u64);
    }
    let events_sha256 = nivra_core::hash::hex_encode(&hash.finalize());
    let universe = instruments
        .iter()
        .filter(|instrument| seen.contains(&instrument.key))
        .collect::<Vec<_>>();
    let keys = universe
        .iter()
        .map(|instrument| instrument.key.as_str())
        .collect::<Vec<_>>();
    let avg_daily_volumes = c.quote_source().average_daily_volumes(&keys, c.session)?;
    let manifest = serde_json::to_vec(&json!({
        "schema":1,
        "session":c.session,
        "previous_session":c.previous_session,
        "capital":c.allocation().map_err(|_| "positive_paper_capital_required".to_string())?,
        "universe":universe,
        "avg_daily_volumes":avg_daily_volumes,
        "events_sha256":events_sha256,
        "synthetic":false,
        "max_observation_gap_ms":max_gap_ms.max(1),
        "paper_costs":c.paper_costs,
        "execution":{
            "session_start_minute":c.execution.session_start_minute,
            "session_end_minute":c.execution.session_end_minute
        },
        "provenance":{
            "source":"closed_paper_book_quote_journal_read_only",
            "legacy_quote_purpose_unknown":0,
            "quote_tape_gaps":gaps,
            "previous_session_semantics":"verified_calendar_trading_day",
            "max_observation_gap_ms_semantics":"observed_max_receipt_gap_not_an_engine_tolerance"
        }
    }))
    .map_err(|_| "quote_tape_write_failed".to_string())?;
    let mut file = create("manifest.json")?;
    file.write_all(&manifest).map_err(io)?;
    file.sync_all().map_err(io)?;
    fs::File::open(output)
        .and_then(|directory| directory.sync_all())
        .map_err(io)?;
    Ok(json!({
        "session":c.session,
        "events":count,
        "observations":observations,
        "instruments":universe.len(),
        "first_at_ms":first,
        "last_at_ms":last,
        "quote_tape_gaps":gaps,
        "events_sha256":events_sha256,
        "manifest_sha256":digest(&manifest),
    }))
}
