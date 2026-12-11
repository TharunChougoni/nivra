//! Entry authority for each sleeve in a paper book.
use nivra_core::book::SleeveId;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assignment {
    sleeve: SleeveId,
    writer: Option<String>,
    generation: i64,
}

impl Assignment {
    pub fn writer(&self) -> Option<&str> {
        self.writer.as_deref()
    }

    pub fn generation(&self) -> i64 {
        self.generation
    }
}

pub fn ensure(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS sleeve_writer (
            sleeve TEXT PRIMARY KEY CHECK(sleeve IN ('options', 'cash_intraday', 'cash_swing')),
            writer TEXT CHECK(writer <> ''),
            generation INTEGER NOT NULL CHECK(generation > 0)
        ) STRICT;
        CREATE TABLE IF NOT EXISTS desk_applied (
            decision_id INTEGER PRIMARY KEY CHECK(decision_id > 0),
            sleeve TEXT NOT NULL CHECK(sleeve IN ('options', 'cash_intraday', 'cash_swing')),
            slot TEXT CHECK(slot IN ('open', 'midday', 'afternoon')),
            choice TEXT CHECK(choice <> ''),
            generation INTEGER NOT NULL CHECK(generation >= 0),
            applied_ms INTEGER NOT NULL
        ) STRICT",
    )
}

/// A desk decision the book takes, keyed by its `desk_decision` id in the
/// research record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeskSwitch<'a> {
    pub decision_id: i64,
    pub sleeve: SleeveId,
    pub slot: Option<&'a str>,
    pub choice: Option<&'a str>,
    /// The writer generation the desk read; 0 for a sleeve never assigned.
    pub generation: i64,
    pub now_ms: i64,
}

/// The sleeve's writer generation; 0 before the first assignment.
pub fn generation(db: &Connection, sleeve: SleeveId) -> rusqlite::Result<i64> {
    Ok(read(db, sleeve)?.map_or(0, |assignment| assignment.generation))
}

/// Record the switch in the transaction that checks the sleeve's writer has
/// not moved since the desk read it. `Some(code)` refuses it; a decision
/// already recorded is not recorded twice.
pub fn record_switch(
    tx: &Transaction<'_>,
    switch: &DeskSwitch<'_>,
) -> rusqlite::Result<Option<&'static str>> {
    if applied(tx, switch.decision_id)? {
        return Ok(None);
    }
    if generation(tx, switch.sleeve)? != switch.generation {
        return Ok(Some("desk_decision_stale_generation"));
    }
    tx.execute(
        "INSERT INTO desk_applied (decision_id, sleeve, slot, choice, generation, applied_ms)
         VALUES (?, ?, ?, ?, ?, ?)",
        params![
            switch.decision_id,
            switch.sleeve.as_str(),
            switch.slot,
            switch.choice,
            switch.generation,
            switch.now_ms
        ],
    )?;
    Ok(None)
}

/// Undo a recorded switch whose strategy library write failed.
pub fn forget_switch(tx: &Transaction<'_>, decision_id: i64) -> rusqlite::Result<()> {
    tx.execute(
        "DELETE FROM desk_applied WHERE decision_id = ?",
        [decision_id],
    )?;
    Ok(())
}

/// Whether the book took this decision.
pub fn applied(db: &Connection, decision_id: i64) -> rusqlite::Result<bool> {
    Ok(db
        .query_row(
            "SELECT 1 FROM desk_applied WHERE decision_id = ?",
            [decision_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

pub fn read(db: &Connection, sleeve: SleeveId) -> rusqlite::Result<Option<Assignment>> {
    let mut stmt = db.prepare("SELECT writer, generation FROM sleeve_writer WHERE sleeve = ?")?;
    stmt.query_row([sleeve.as_str()], |row| {
        Ok(Assignment {
            sleeve,
            writer: row.get(0)?,
            generation: row.get(1)?,
        })
    })
    .optional()
}

/// Only authority selection calls this. A stale expected assignment or a
/// second initializer loses the write, even when the writer's name matches.
/// A suspended sleeve retains its generation with a NULL writer.
pub fn assign(
    db: &Connection,
    sleeve: SleeveId,
    expected: Option<&Assignment>,
    writer: Option<&str>,
) -> rusqlite::Result<Option<Assignment>> {
    let (changed, generation) = match expected {
        None => (
            db.execute(
                "INSERT INTO sleeve_writer VALUES (?, ?, 1) ON CONFLICT(sleeve) DO NOTHING",
                params![sleeve.as_str(), writer],
            )?,
            1,
        ),
        Some(prior) if prior.sleeve == sleeve => {
            let generation = prior
                .generation
                .checked_add(i64::from(prior.writer() != writer))
                .ok_or(rusqlite::Error::IntegralValueOutOfRange(
                    2,
                    prior.generation,
                ))?;
            let changed = db.execute(
                "UPDATE sleeve_writer SET writer = ?, generation = ?
                 WHERE sleeve = ? AND generation = ? AND writer IS ?",
                params![
                    writer,
                    generation,
                    sleeve.as_str(),
                    prior.generation,
                    prior.writer()
                ],
            )?;
            (changed, generation)
        }
        Some(_) => return Ok(None),
    };
    Ok((changed == 1).then(|| Assignment {
        sleeve,
        writer: writer.map(str::to_owned),
        generation,
    }))
}

/// Check an entry using the transaction that records its outcome and fill.
pub fn refusal(
    tx: &Transaction<'_>,
    sleeve: SleeveId,
    writer: &str,
    receipt: Option<&Assignment>,
) -> rusqlite::Result<Option<&'static str>> {
    let Some(receipt) = receipt.filter(|r| r.sleeve == sleeve && r.writer() == Some(writer)) else {
        return Ok(Some("sleeve_writer_unauthorized"));
    };
    Ok((read(tx, sleeve)?.as_ref() != Some(receipt)).then_some("sleeve_writer_stale"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_writers_cannot_claim_one_sleeve() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("paper.sqlite");
        let first = Connection::open(&path).unwrap();
        let mut second = Connection::open(&path).unwrap();
        ensure(&first).unwrap();

        let options = assign(&first, SleeveId::Options, None, Some("a"))
            .unwrap()
            .unwrap();
        assert!(
            assign(&second, SleeveId::Options, None, Some("b"))
                .unwrap()
                .is_none()
        );
        let cash = assign(&second, SleeveId::CashIntraday, None, Some("a"))
            .unwrap()
            .unwrap();
        let same = assign(&second, SleeveId::Options, Some(&options), Some("a"))
            .unwrap()
            .unwrap();
        assert_eq!(same, options);
        assign(&first, SleeveId::Options, Some(&options), Some("b"))
            .unwrap()
            .unwrap();
        assert!(
            assign(&second, SleeveId::Options, Some(&options), Some("a"))
                .unwrap()
                .is_none()
        );

        let tx = second
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        assert_eq!(
            refusal(&tx, SleeveId::Options, "a", Some(&options)).unwrap(),
            Some("sleeve_writer_stale")
        );
        assert_eq!(
            refusal(&tx, SleeveId::Options, "a", Some(&cash)).unwrap(),
            Some("sleeve_writer_unauthorized")
        );
        assert_eq!(
            refusal(&tx, SleeveId::CashIntraday, "a", Some(&cash)).unwrap(),
            None
        );
    }
}
