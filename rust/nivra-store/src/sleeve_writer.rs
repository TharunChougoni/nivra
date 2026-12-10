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
        ) STRICT",
    )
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
