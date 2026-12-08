//! `nivra archive measure-spreads`: read recorded cash and option quotes from
//! the market archive and write a versioned [`SpreadModel`] JSON file.

use super::{ArchiveClient, Result};
use chrono::NaiveDate;
use nivra_store::market_archive;
use serde_json::{Value, json};
use std::{io::Write, os::unix::fs::OpenOptionsExt, path::Path};

pub(super) fn run(
    db: &mut ArchiveClient,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    output: &Path,
) -> Result<Value> {
    let model = market_archive::measure_spreads(db, from, to)?;
    model.validate()?;
    let bytes = serde_json::to_vec_pretty(&model)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(output)
        .map_err(|_| "spread_model_output_unwritable")?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    Ok(json!({
        "output": output,
        "model_sha256": nivra_core::replay::digest(&bytes),
        "version": model.version,
        "session_count": model.session_count,
        "sessions": model.sessions,
        "cash_observations": model.cash.observations,
        "option_observations": model.options.observations,
        "dropped_quotes": model.dropped_quotes,
        "cash_fallback_bps": model.cash.fallback_bps,
        "option_fallback_bps": model.options.fallback_bps,
        "caveat": model.caveat,
    }))
}
