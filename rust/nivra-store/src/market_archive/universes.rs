//! Frozen dated cash instrument universes for archive-window paper replays.
use super::{Client, Result};
use chrono::NaiveDate;
use nivra_core::execution::Instrument;
use std::collections::BTreeSet;

pub const MAX_SESSION_UNIVERSE_INSTRUMENTS: usize = 20_000;

fn valid_instruments(instruments: &[Instrument]) -> bool {
    if instruments.is_empty() || instruments.len() > MAX_SESSION_UNIVERSE_INSTRUMENTS {
        return false;
    }
    let mut keys = BTreeSet::new();
    instruments.iter().all(|instrument| {
        !instrument.key.is_empty()
            && !instrument.symbol.is_empty()
            && !instrument.series.is_empty()
            && keys.insert(instrument.key.as_str())
    })
}

/// Store the frozen cash instrument universe for `session`. Returns `false`
/// when an identical universe is already recorded, and fails on any mismatch.
pub fn write_session_universe(
    db: &mut Client,
    session: NaiveDate,
    instruments: &[Instrument],
) -> Result<bool> {
    if !valid_instruments(instruments) {
        return Err("archive_session_universe_invalid".into());
    }
    let body = serde_json::to_value(instruments)?;
    let inserted = db.execute(
        "INSERT INTO session_universes (session, instruments)
         VALUES ($1, $2) ON CONFLICT (session) DO NOTHING",
        &[&session, &body],
    )?;
    if inserted == 0 {
        let same = db
            .query_one(
                "SELECT instruments = $2 FROM session_universes WHERE session = $1",
                &[&session, &body],
            )?
            .get::<_, bool>(0);
        if !same {
            return Err("archive_session_universe_conflict".into());
        }
        return Ok(false);
    }
    Ok(true)
}

/// Read the frozen cash instrument universe recorded for `session`.
pub fn session_universe(db: &mut Client, session: NaiveDate) -> Result<Option<Vec<Instrument>>> {
    let Some(row) = db.query_opt(
        "SELECT instruments FROM session_universes WHERE session = $1",
        &[&session],
    )?
    else {
        return Ok(None);
    };
    let instruments: Vec<Instrument> = serde_json::from_value(row.get(0))?;
    if !valid_instruments(&instruments) {
        return Err("archive_session_universe_invalid".into());
    }
    Ok(Some(instruments))
}

/// Read the newest frozen cash instrument universe recorded in the archive.
pub fn latest_session_universe(db: &mut Client) -> Result<Option<(NaiveDate, Vec<Instrument>)>> {
    let Some(row) = db.query_opt(
        "SELECT session, instruments FROM session_universes ORDER BY session DESC LIMIT 1",
        &[],
    )?
    else {
        return Ok(None);
    };
    let session: NaiveDate = row.get(0);
    let instruments: Vec<Instrument> = serde_json::from_value(row.get(1))?;
    if !valid_instruments(&instruments) {
        return Err("archive_session_universe_invalid".into());
    }
    Ok(Some((session, instruments)))
}
