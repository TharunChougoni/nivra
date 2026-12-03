use nivra_core::futures::{FuturesBook, FuturesEvent, FuturesInput};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    io::{BufRead, BufReader, Read},
    path::Path,
};

const TERMS_LIMIT: u64 = 4 * 1024 * 1024;
const ROW_LIMIT: usize = 16 * 1024;
const EVENT_LIMIT: usize = 20_000;

pub fn run(terms: &Path, events: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let mut bytes = Vec::new();
    super::replay::open(terms)?
        .take(TERMS_LIMIT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > TERMS_LIMIT {
        return Err("futures_terms_limit".into());
    }
    let input: FuturesInput =
        serde_json::from_slice(&bytes).map_err(|_| "futures_terms_invalid")?;
    let mut book = FuturesBook::new(input)?;
    let mut reader = BufReader::new(super::replay::open(events)?);
    let mut row = Vec::new();
    let mut effects = Vec::new();
    let mut digest = Sha256::new();
    let mut event_count = 0;
    loop {
        row.clear();
        let count = reader
            .by_ref()
            .take((ROW_LIMIT + 1) as u64)
            .read_until(b'\n', &mut row)?;
        if count == 0 {
            break;
        }
        event_count += 1;
        if count > ROW_LIMIT || event_count > EVENT_LIMIT {
            return Err("futures_journal_limit".into());
        }
        digest.update(&row);
        let event: FuturesEvent =
            serde_json::from_slice(&row).map_err(|_| "futures_event_invalid")?;
        let id = event.id.clone();
        if let Some(effect) = book.apply(event)? {
            effects.push((id, effect));
        }
    }
    let events_sha256: String = digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    println!(
        "{}",
        json!({
            "terms_sha256": nivra_core::replay::digest(&bytes),
            "events_sha256": events_sha256,
            "book": book.report()?,
            "effects": effects,
        })
    );
    Ok(())
}
