//! Read-only access to `research_history`: outside market data that
//! `packaging/research/load_release.py` loads as whole, checked releases.
//!
//! Every read opens one repeatable-read, read-only transaction, resolves the
//! release inside it and reads only that release's rows. A research job can
//! therefore never change this schema or the live archive, and a release made
//! active during a read cannot mix into it. Prices are stored unadjusted; the
//! daily reader restates them with the release's own splits and bonuses, the
//! same way the archive reader does.
use super::{
    Client, Result,
    backtest::{
        Bar, BarCoverage, BarSnapshot, BarSnapshotBuilder, BarUnit, BarWindow, ReplayInput,
        date_literal, ids_literal, replay_rows,
    },
};
use chrono::NaiveDate;
use nivra_core::corporate::{ActionKind, RecordedAction, Rule, ShareRatio};
use postgres::{IsolationLevel, Transaction, error::SqlState};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

mod options;
pub use options::{
    HistoryIndexBar, HistoryOptionBar, HistoryOptionContract, OptionSessionData,
    OptionSessionReader, OptionSessionRef, option_session_data, usable_option_sessions,
};

/// The budget for resolving a release on its own.
const RESOLVE_BUDGET: Duration = Duration::from_secs(3);

/// Names one dataset's release. Without a checksum the read uses the release
/// the dataset has active; with one it uses exactly that release and refuses
/// any other.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseRef {
    /// The dataset, such as `nse_daily`.
    pub name: String,
    /// SHA-256 of the release's `manifest.json`, lowercase hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_sha256: Option<String>,
}

impl ReleaseRef {
    pub fn active(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            manifest_sha256: None,
        }
    }

    pub fn pinned(name: impl Into<String>, manifest_sha256: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            manifest_sha256: Some(manifest_sha256.into()),
        }
    }

    pub fn validate(&self) -> bool {
        !self.name.is_empty()
            && self.name.len() <= 64
            && self
                .name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            && self
                .manifest_sha256
                .as_ref()
                .is_none_or(|sha| nivra_core::hash::is_sha256_hex(sha))
    }
}

/// The release a read used. Readers only ever return a complete one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseInfo {
    pub release_id: i32,
    pub name: String,
    pub manifest_sha256: String,
    pub complete: bool,
}

/// Create or upgrade the `research_history` schema in one transaction. Safe to
/// repeat; it never touches a loaded release.
pub fn init(db: &mut Client) -> Result<()> {
    let mut tx = db.transaction()?;
    tx.batch_execute(include_str!(
        "../../../../packaging/research/research_history_schema.sql"
    ))?;
    tx.commit()?;
    db.batch_execute("RESET search_path")?;
    Ok(())
}

/// Resolve a release to the one complete release it names.
pub fn resolve_release(db: &mut Client, release: &ReleaseRef) -> Result<ReleaseInfo> {
    let mut tx = read_only(db, RESOLVE_BUDGET)?;
    let info = resolve_in(&mut tx, release, None)?;
    tx.commit()?;
    Ok(info)
}

/// Resolve a release to the one complete daily release it names, refusing
/// missing, incomplete or non-daily releases.
pub fn resolve_daily_release(db: &mut Client, release: &ReleaseRef) -> Result<ReleaseInfo> {
    let mut tx = read_only(db, RESOLVE_BUDGET)?;
    let info = resolve_in(&mut tx, release, Some("day"))?;
    tx.commit()?;
    Ok(info)
}

/// Latest usable session date inside one complete release, read in a single
/// repeatable-read snapshot.
pub fn release_max_date(db: &mut Client, release: &ReleaseRef) -> Result<Option<NaiveDate>> {
    let mut tx = read_only(db, Duration::from_secs(10))?;
    let info = resolve_in(&mut tx, release, None)?;
    let unit: Option<String> = tx
        .query_one(
            "SELECT manifest->>'unit' FROM research_history.releases WHERE release_id = $1",
            &[&info.release_id],
        )?
        .get(0);
    let max_date = match unit.as_deref() {
        Some("day") => tx
            .query_one(
                "SELECT max(day) FROM research_history.daily_bars WHERE release_id = $1",
                &[&info.release_id],
            )?
            .get(0),
        Some("minute") => tx
            .query_one(
                "SELECT max(session) FROM research_history.option_sessions
                 WHERE release_id = $1 AND usable",
                &[&info.release_id],
            )?
            .get(0),
        _ => None,
    };
    tx.commit()?;
    Ok(max_date)
}

pub(super) fn read_only(db: &mut Client, budget: Duration) -> Result<Transaction<'_>> {
    let mut tx = db
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()?;
    let timeout = format!("{}ms", budget.as_millis().clamp(1, 600_000));
    tx.query_one(
        "SELECT set_config('statement_timeout', $1, true)",
        &[&timeout],
    )?;
    Ok(tx)
}

/// Resolve inside the read's own snapshot. `unit` is the manifest's `unit`
/// the reader needs, so a minute release is never read as daily bars.
pub(super) fn resolve_in(
    tx: &mut Transaction<'_>,
    release: &ReleaseRef,
    unit: Option<&str>,
) -> Result<ReleaseInfo> {
    if !release.validate() {
        return Err("research_history_release_invalid".into());
    }
    let row = tx
        .query_opt(
            "SELECT r.release_id, r.name, r.manifest_sha256, r.complete, r.manifest->>'unit'
             FROM research_history.releases r
             WHERE CASE WHEN $2::text IS NULL
                   THEN r.release_id = (SELECT a.release_id FROM research_history.active_releases a
                                        WHERE a.name = $1)
                   ELSE r.manifest_sha256 = $2 END",
            &[&release.name, &release.manifest_sha256],
        )
        .map_err(|error| -> Box<dyn std::error::Error> {
            match error.code() {
                Some(code)
                    if *code == SqlState::UNDEFINED_TABLE
                        || *code == SqlState::INVALID_SCHEMA_NAME =>
                {
                    "research_history_schema_missing".into()
                }
                _ => error.into(),
            }
        })?
        .ok_or("research_history_release_missing")?;
    let info = ReleaseInfo {
        release_id: row.get(0),
        name: row.get(1),
        manifest_sha256: row.get(2),
        complete: row.get(3),
    };
    if info.name != release.name {
        return Err("research_history_release_mismatch".into());
    }
    if !info.complete {
        return Err("research_history_release_incomplete".into());
    }
    if unit.is_some_and(|unit| row.get::<_, Option<&str>>(4) != Some(unit)) {
        return Err("research_history_release_unit_mismatch".into());
    }
    Ok(info)
}

/// One recorded split or bonus as the release states it. The ratio is taken
/// as stated and never derived from prices.
fn share_action(
    key: &str,
    ex_date: NaiveDate,
    kind: &str,
    shares_before: i32,
    shares_after: i32,
) -> Result<RecordedAction> {
    let kind = match kind {
        "split" => ActionKind::Split,
        "bonus" => ActionKind::Bonus,
        _ => return Err("corporate_action_kind_invalid".into()),
    };
    let share = |count: i32| u32::try_from(count).map_err(|_| "corporate_action_ratio_invalid");
    let ratio = ShareRatio::new(share(shares_before)?, share(shares_after)?)?;
    Ok(RecordedAction::new(
        key,
        ex_date,
        kind,
        Rule::Shares(ratio),
    )?)
}

/// The ordered identity of a daily window, as `bar_snapshot` computes it for
/// the archive.
pub fn daily_snapshot(
    db: &mut Client,
    release: &ReleaseRef,
    window: &BarWindow,
    budget: Duration,
) -> Result<(ReleaseInfo, BarSnapshot)> {
    let deadline = Instant::now() + budget;
    let mut snapshot = BarSnapshotBuilder::default();
    let (info, _) = read_daily_batches(db, release, window, budget, |at, keys, bars| {
        if Instant::now() >= deadline {
            return Err("research_history_wall_budget".into());
        }
        snapshot.push(at, keys, bars);
        Ok(())
    })?;
    Ok((info, snapshot.finish()))
}

/// Stream a release's daily bars in date order, one batch per session, with
/// the same restatement, rejection and coverage rules as `read_bar_batches`.
/// An earlier price stretch that a demerger cut off is its own `#n` key, and
/// an action recorded on one stretch never restates another.
pub fn read_daily_batches(
    db: &mut Client,
    release: &ReleaseRef,
    window: &BarWindow,
    statement_budget: Duration,
    on_batch: impl FnMut(i64, &[String], &[Bar]) -> Result<()>,
) -> Result<(ReleaseInfo, BarCoverage)> {
    if !window.validate() {
        return Err("research_history_window_invalid".into());
    }
    if window.unit != BarUnit::Day {
        return Err("research_history_unit_unsupported".into());
    }
    let mut tx = read_only(db, statement_budget)?;
    let info = resolve_in(&mut tx, release, Some("day"))?;
    let mut keys = Vec::new();
    let mut index = BTreeMap::new();
    for row in tx.query(
        "SELECT instrument_id, key FROM research_history.instruments
         WHERE release_id = $1 AND ($2::text[] IS NULL OR key = ANY($2))
         ORDER BY key COLLATE \"C\"",
        &[&info.release_id, &window.instruments],
    )? {
        index.insert(row.get::<_, i32>(0), keys.len());
        keys.push(row.get::<_, String>(1));
    }
    // The whole release needs no id filter, which keeps the scan a plain
    // ordered read of the compressed chunks.
    let ids = match window.instruments {
        Some(_) => format!("AND instrument_id = ANY({})", ids_literal(index.keys())),
        None => String::new(),
    };
    let select = format!(
        "SELECT day, instrument_id, o, h, l, c, volume FROM research_history.daily_bars
         WHERE release_id = {} AND day BETWEEN {} AND {} {ids}
         ORDER BY day, instrument_id",
        info.release_id,
        date_literal(window.from),
        date_literal(window.to),
    );
    let mut actions = Vec::new();
    for row in tx.query(
        "SELECT instrument_id, ex_date, kind, shares_before, shares_after
         FROM research_history.corporate_actions
         WHERE release_id = $1 AND ex_date BETWEEN $2 AND $3
         ORDER BY instrument_id, ex_date, kind",
        &[&info.release_id, &window.from, &window.to],
    )? {
        let Some(&position) = index.get(&row.get::<_, i32>(0)) else {
            continue;
        };
        actions.push((
            position,
            share_action(
                &keys[position],
                row.get(1),
                row.get(2),
                row.get(3),
                row.get(4),
            )?,
        ));
    }
    let release_id = info.release_id;
    let coverage = replay_rows(
        &mut tx,
        window,
        ReplayInput {
            keys,
            index,
            actions,
        },
        &select,
        |tx, candidates| {
            Ok(tx
                .query(
                    "SELECT DISTINCT day FROM research_history.daily_bars
                     WHERE release_id = $1 AND day = ANY($2)",
                    &[&release_id, &candidates],
                )?
                .into_iter()
                .map(|row| row.get(0))
                .collect::<BTreeSet<NaiveDate>>())
        },
        on_batch,
    )?;
    tx.commit()?;
    Ok((info, coverage))
}

/// Unix milliseconds of an IST session's first and next session's first minute.
fn session_bounds(session: NaiveDate) -> Result<(i64, i64)> {
    let next = session
        .succ_opt()
        .ok_or("research_history_session_invalid")?;
    Ok((
        nivra_core::time::ist_midnight_ms(session),
        nivra_core::time::ist_midnight_ms(next),
    ))
}

#[cfg(test)]
mod tests;
