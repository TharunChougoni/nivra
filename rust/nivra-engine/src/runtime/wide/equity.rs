//! Account-equity checkpoints, kept in memory and in the session's
//! `equity.sqlite`.
//!
//! The dashboard's "today's change" and "deepest drawdown" read the equity
//! series. A controller restart mid-session must not restart the session's
//! history, so each checkpoint the series keeps is also written under the
//! session date and replayed into the series at startup. The dashboard view
//! builder samples and writes it, off the controller thread and outside the
//! paper book, so the book keeps a single writer. The checkpoints stay display
//! evidence: cash and equity are recorded marks, not an authority to trade.
use super::super::*;
use crate::runtime::web::{EquityCheckpoint, EquitySeries};
use chrono::NaiveDate;

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS equity_point(at INTEGER NOT NULL,session TEXT NOT NULL,cash TEXT NOT NULL,equity TEXT NOT NULL,stale_marks INTEGER,sleeves TEXT,PRIMARY KEY(session,at));";

/// Open the session's checkpoint store, creating it on first use. A lost
/// last checkpoint costs the curve one point, so commits do not wait for the
/// disk.
pub(crate) fn open(directory: &std::path::Path) -> Result<Connection> {
    let db = Connection::open(directory.join("equity.sqlite"))
        .map_err(|_| "equity_checkpoint_open_failed")?;
    db.busy_timeout(Duration::from_secs(1))?;
    db.pragma_update(None, "journal_mode", "WAL")?;
    db.pragma_update(None, "synchronous", "NORMAL")?;
    db.execute_batch(SCHEMA)
        .map_err(|_| "equity_checkpoint_open_failed")?;
    // Older checkpoints have no per-sleeve evidence. Leave them NULL.
    if !db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('equity_point') WHERE name='sleeves')",
        [],
        |row| row.get::<_, bool>(0),
    )? {
        db.execute("ALTER TABLE equity_point ADD COLUMN sleeves TEXT", [])
            .map_err(|_| "equity_checkpoint_upgrade_failed")?;
    }
    Ok(db)
}

/// Record one checkpoint on the series and, when the tail changed, in `db`.
pub(crate) fn sample(
    db: &Connection,
    session: NaiveDate,
    series: &mut EquitySeries,
    checkpoint: EquityCheckpoint<'_>,
) -> Result<bool> {
    if !series.observe(checkpoint) {
        return Ok(false);
    }
    db.execute(
        "INSERT OR REPLACE INTO equity_point(at,session,cash,equity,stale_marks,sleeves) VALUES(?,?,?,?,?,?)",
        rusqlite::params![
            checkpoint.at,
            session.to_string(),
            checkpoint.cash,
            checkpoint.equity,
            checkpoint
                .stale_marks
                .map(|count| i64::try_from(count).unwrap_or(i64::MAX)),
            checkpoint.sleeves.map(serde_json::to_string).transpose()?
        ],
    )
    .map_err(|_| "equity_checkpoint_write_failed")?;
    Ok(true)
}

/// Each sleeve's equity (its cash plus its marked lots) and stale marks at
/// `at`. The sleeves add up to the account's equity.
pub(crate) fn sleeves(
    p: &nivra_core::execution::Portfolio,
    at: i64,
) -> Result<
    std::collections::BTreeMap<nivra_core::book::SleeveId, crate::runtime::web::SleeveCheckpoint>,
> {
    nivra_core::book::SleeveId::ALL
        .into_iter()
        .map(|sleeve| {
            Ok((
                sleeve,
                crate::runtime::web::SleeveCheckpoint {
                    equity: p.sleeve_equity(sleeve)?,
                    stale_marks: p.sleeve_evidence(sleeve, at).stale_marks,
                },
            ))
        })
        .collect()
}

/// Replay this session's recorded checkpoints into a fresh series.
pub(crate) fn restore(
    db: &Connection,
    session: NaiveDate,
    series: &mut EquitySeries,
) -> Result<()> {
    let mut statement = db.prepare(
        "SELECT at,cash,equity,stale_marks,sleeves FROM equity_point WHERE session=? ORDER BY at",
    )?;
    let mut rows = statement.query(rusqlite::params![session.to_string()])?;
    while let Some(row) = rows.next()? {
        let cash = row.get::<_, String>(1)?;
        let equity = row.get::<_, String>(2)?;
        let at = row.get(0)?;
        // One unreadable breakdown loses that row's sleeves, not the rest of the curve.
        let sleeves = row
            .get::<_, Option<String>>(4)?
            .as_deref()
            .and_then(|text| {
                serde_json::from_str(text)
                    .inspect_err(|_| eprintln!("equity_checkpoint_sleeves_invalid at={at}"))
                    .ok()
            });
        series.observe(EquityCheckpoint {
            at,
            sleeves: sleeves.as_ref(),
            cash: &cash,
            equity: &equity,
            stale_marks: row
                .get::<_, Option<i64>>(3)?
                .map(usize::try_from)
                .transpose()?,
        });
    }
    Ok(())
}

/// Record observed writers separately from the library's next choices.
pub(super) fn record_slots(db: &Connection, view: &mut serde_json::Value) -> Result<()> {
    let authority = &view["options_authority"];
    let Some(slots) = authority["slots"].as_object() else {
        return Ok(());
    };
    let active = authority["authority"]["slot"].as_str();
    let writer = view["sleeves"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| r["sleeve"] == "options")
        .and_then(|r| r["entries"]["writers"][0]["id"].as_str());
    if let (Some(slot), Some(id)) = (active, writer) {
        db.execute("INSERT OR IGNORE INTO slot_runner VALUES(?,?)", [slot, id])?;
    }
    let mut observed = serde_json::json!({});
    let mut stmt = db.prepare("SELECT runner FROM slot_runner WHERE slot=? ORDER BY rowid")?;
    for slot in slots.keys() {
        observed[slot] = serde_json::json!(
            stmt.query_map([slot], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        );
    }
    view["options_authority"]["observed"] = observed;
    Ok(())
}

/// The dashboard's per-sleeve daily history and the options slot runners,
/// beside the checkpoints. `opening` is written by the session's first sample
/// and kept; `transfers` is the capital moved during the session and `close`
/// the sealed book's sleeves, written once at the seal.
pub(crate) const DAY_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS sleeve_day(session TEXT PRIMARY KEY,opening TEXT NOT NULL,marks TEXT NOT NULL,transfers TEXT NOT NULL,close TEXT);
CREATE TABLE IF NOT EXISTS slot_runner(slot TEXT NOT NULL,runner TEXT NOT NULL,PRIMARY KEY(slot,runner));";

type BySleeve = std::collections::BTreeMap<nivra_core::book::SleeveId, nivra_core::finance::Amount>;

/// What a session's daily result is measured from: each sleeve's opening
/// equity, fixed for the session, and the capital moved in (+) or out (−)
/// since. A sleeve's day is `equity - opening - transfers`.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct DayBasis {
    pub opening: Option<BySleeve>,
    pub transfers: BySleeve,
}

/// Each sleeve's allocations dated `session`.
pub(crate) fn day_transfers(
    p: &nivra_core::execution::Portfolio,
    session: NaiveDate,
) -> Result<BySleeve> {
    let mut out = BySleeve::new();
    for a in &p.allocations {
        if nivra_core::time::ist_date_opt(a.at_ms) == Some(session) {
            let sum = out
                .entry(a.sleeve)
                .or_insert(nivra_core::finance::Amount::ZERO);
            *sum = sum.checked_add(a.amount)?;
        }
    }
    Ok(out)
}

/// Record one sample of the session's sleeves and return the session's
/// fixed basis. The first sample writes the opening: the risk baselines less
/// the session's transfers so far, so a baseline a transfer or a reviewed
/// reset moved later never changes it. A closed book writes its close once.
pub(crate) fn record_day(
    db: &Connection,
    session: NaiveDate,
    p: &nivra_core::execution::Portfolio,
    marks: &std::collections::BTreeMap<
        nivra_core::book::SleeveId,
        crate::runtime::web::SleeveCheckpoint,
    >,
) -> Result<DayBasis> {
    let transfers = day_transfers(p, session)?;
    let opening = p
        .risk
        .as_ref()
        .map(|risk| {
            risk.sleeve_baselines
                .iter()
                .map(|(id, b)| {
                    let moved = transfers
                        .get(id)
                        .copied()
                        .unwrap_or(nivra_core::finance::Amount::ZERO);
                    Ok((*id, b.observed().checked_sub(moved)?))
                })
                .collect::<Result<BySleeve>>()
        })
        .transpose()?;
    let close = p.closed.then(|| {
        marks
            .iter()
            .map(|(id, m)| (*id, m.equity))
            .collect::<BySleeve>()
    });
    let opening: String = db.query_row(
        "INSERT INTO sleeve_day(session,opening,marks,transfers,close) VALUES(?1,?2,?3,?4,?5)
         ON CONFLICT(session) DO UPDATE SET marks=excluded.marks,transfers=excluded.transfers,
         opening=CASE WHEN sleeve_day.opening='null' THEN excluded.opening ELSE sleeve_day.opening END,
         close=coalesce(sleeve_day.close,excluded.close) RETURNING opening",
        rusqlite::params![
            session.to_string(),
            serde_json::to_string(&opening)?,
            serde_json::to_string(marks)?,
            serde_json::to_string(&transfers)?,
            close.map(|c| serde_json::to_string(&c)).transpose()?,
        ],
        |r| r.get(0),
    )?;
    Ok(DayBasis {
        opening: serde_json::from_str(&opening)?,
        transfers,
    })
}

/// The session's opening as an earlier run of this session wrote it.
pub(crate) fn stored_opening(db: &Connection, session: NaiveDate) -> Result<Option<BySleeve>> {
    use rusqlite::OptionalExtension;
    let raw: Option<String> = db
        .query_row(
            "SELECT opening FROM sleeve_day WHERE session=?",
            [session.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    Ok(raw
        .map(|raw| serde_json::from_str(&raw))
        .transpose()?
        .flatten())
}

/// Put the session's fixed basis on each sleeve row the view shows, so
/// "today" on every page is measured the same way.
pub(crate) fn annotate_day(view: &mut serde_json::Value, basis: &DayBasis) {
    for row in view["sleeves"].as_array_mut().into_iter().flatten() {
        let Some(id) = nivra_core::book::SleeveId::ALL
            .into_iter()
            .find(|id| row["sleeve"] == id.as_str())
        else {
            continue;
        };
        row["opening_equity"] = serde_json::json!(basis.opening.as_ref().and_then(|o| o.get(&id)));
        row["day_transfers"] = serde_json::json!(
            basis
                .transfers
                .get(&id)
                .copied()
                .unwrap_or(nivra_core::finance::Amount::ZERO)
        );
    }
}
