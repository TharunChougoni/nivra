//! Entry authority, risk and holdings for the Overview sleeve rows.
use super::*;
use nivra_core::sleeve::Sleeve;
use nivra_store::sleeve_writer::{self, Assignment};
use serde_json::{Value, json};

/// A strategy run that may open new risk on one sleeve.
struct Writer {
    kind: &'static str,
    id: String,
    basis: Option<String>,
    version: Option<String>,
}

impl Writer {
    fn json(&self) -> Value {
        let mut row = json!({"kind": self.kind, "id": self.id});
        if let Some(basis) = &self.basis {
            row["basis"] = json!(basis);
        }
        if let Some(version) = &self.version {
            row["version"] = json!(version);
        }
        row
    }
}

/// One row per funded sleeve. `strategy` is the controller's
/// `strategy_execution` projection, whose `options` block is the options
/// sleeve's own executor, `risk` its `risk_status` and `entry_status`
/// the book-wide entry gate.
pub(in crate::runtime::wide) fn rows(
    db: &Connection,
    p: &Portfolio,
    now: i64,
    strategy: &Value,
    risk: &Value,
    entry_status: &str,
) -> Result<Value> {
    let mut rows = Vec::new();
    for view in p.sleeve_views()? {
        let run = strategy_run_writer(match view.sleeve {
            Sleeve::Cash => strategy,
            Sleeve::Options => &strategy["options"],
        });
        let receipt = sleeve_writer::read(db, view.sleeve)?;
        let owner = receipt.as_ref().and_then(Assignment::writer);
        let run = run.as_ref().filter(|run| owner == Some(run.id.as_str()));
        let writer = run.map(Writer::json);
        let blocked = blocking_reason(p, risk, entry_status, writer.is_some());
        let status = if blocked.is_none() {
            "active"
        } else {
            "standing_down"
        };
        let inherited = run.map(|run| inherited_positions(p, view.sleeve, &run.id));
        rows.push(json!({
            "sleeve": view.sleeve,
            "capital": view.capital,
            "cash": view.cash,
            "equity": view.equity,
            "pnl": view.pnl,
            "exposure": view.exposure,
            "open_positions": view.open_positions,
            "evidence": p.sleeve_evidence(view.sleeve, now),
            "risk": {"enabled": risk["enabled"], "mode": risk["mode"], "latch": risk["latch"]},
            "entries": {"status": status, "reason": blocked, "assignment": receipt,
                "writers": writer.into_iter().collect::<Vec<_>>()},
            "inherited_positions": inherited,
        }));
    }
    Ok(Value::Array(rows))
}

/// The strategy run that may open new risk in its sleeve, as the controller
/// reports it. A run that is calling a worker still holds the sleeve; only a blocked one
/// with nothing to run writes nothing.
fn strategy_run_writer(strategy: &Value) -> Option<Writer> {
    if strategy["enabled"] != true || strategy["state"] == "blocked" {
        return None;
    }
    let active = strategy.get("strategy")?.as_object()?;
    let basis = active
        .get("basis")
        .and_then(|b| b.as_str())
        .map(str::to_owned);
    // An accepted run's id is the version that opens its fills. A fallback run
    // is named by its configured reference, and its id carries that name.
    let version = (basis.as_deref() != Some("accepted"))
        .then(|| active.get("name").and_then(|v| v.as_str()))
        .flatten()
        .map(str::to_owned);
    Some(Writer {
        kind: "strategy_run",
        id: active.get("strategy_id")?.as_str()?.to_owned(),
        basis,
        version,
    })
}

/// Why nothing may open new risk in a sleeve right now. The book-level gates
/// outrank the entry paths. With no writer, an active strategy lane says no
/// run holds this sleeve; otherwise the entry gate's own reason says why.
fn blocking_reason(
    p: &Portfolio,
    risk: &Value,
    entry_status: &str,
    has_writer: bool,
) -> Option<String> {
    if p.halted {
        return Some("risk_halted_protective_exits_only".into());
    }
    if p.stopped {
        return Some("operator_stopped".into());
    }
    if p.closed {
        return Some("outside_session".into());
    }
    if risk["mode"] == "reducing" {
        return Some("risk_reducing".into());
    }
    if has_writer {
        return None;
    }
    Some(if entry_status == "strategy_execution_active" {
        "no_strategy_run_here".to_string()
    } else {
        entry_status.to_string()
    })
}

/// Held lots whose opening run is not `run`.
fn inherited_positions(p: &Portfolio, sleeve: Sleeve, run: &str) -> usize {
    p.positions
        .values()
        .filter(|position| Sleeve::of_key(&position.instrument.key) == sleeve)
        .filter(|position| {
            nivra_core::decision::position_origin(p, position).is_some_and(|origin| origin != run)
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nivra_core::execution::{ExitIntent, Position};
    use nivra_core::sleeve::Allocation;

    fn lot() -> Position {
        Position {
            instrument: Instrument {
                key: "NSE_EQ|INE002A01018".into(),
                symbol: "RELIANCE".into(),
                series: "EQ".into(),
                tick: Price::parse("0.05").unwrap(),
                etf: false,
            },
            units: 10,
            entry: Price::parse("100").unwrap(),
            mark: Price::parse("101").unwrap(),
            marked_at: 1_000,
            exit_intent: Some(ExitIntent {
                stop: Some(Price::parse("95").unwrap()),
                ..ExitIntent::default()
            }),
            exit_trigger: None,
            decision_id: Some("d".into()),
            strategy_origin: Some("run_a".into()),
            contract: None,
        }
    }

    fn book() -> Portfolio {
        let mut p = Portfolio::with_allocations(vec![
            Allocation {
                at_ms: 0,
                sleeve: Sleeve::Cash,
                amount: a("1000"),
                reason: "fixture".into(),
            },
            Allocation {
                at_ms: 0,
                sleeve: Sleeve::Options,
                amount: a("500"),
                reason: "fixture".into(),
            },
        ]);
        let position = lot();
        p.positions
            .insert(position.instrument.key.clone(), position);
        p
    }

    fn run(id: &str) -> Value {
        json!({"enabled":true,"state":"ready","strategy":{"strategy_id":id,"basis":"accepted"}})
    }

    fn authority(cash: &str) -> Connection {
        let db = Connection::open_in_memory().unwrap();
        sleeve_writer::ensure(&db).unwrap();
        sleeve_writer::assign(&db, Sleeve::Cash, None, Some(cash))
            .unwrap()
            .unwrap();
        db
    }

    #[test]
    fn a_sleeve_names_the_run_that_may_open_risk_and_what_it_inherits() {
        let rows = rows(
            &authority("run_b"),
            &book(),
            1_500,
            &run("run_b"),
            &json!({"enabled":true,"mode":"active"}),
            "strategy_execution_active",
        )
        .unwrap();
        let cash = &rows[0];
        assert_eq!(cash["sleeve"], "cash");
        assert_eq!(cash["entries"]["status"], "active");
        assert_eq!(cash["entries"]["writers"][0]["kind"], "strategy_run");
        assert_eq!(cash["entries"]["writers"][0]["id"], "run_b");
        assert_eq!(cash["entries"]["assignment"]["writer"], "run_b");
        assert_eq!(cash["entries"]["assignment"]["generation"], 1);
        // The held lot was opened by run_a, which no longer writes the sleeve.
        assert_eq!(cash["inherited_positions"], 1);
        assert_eq!(cash["exposure"], json!(a("1000").to_string()));
        assert_eq!(cash["evidence"]["oldest_mark_age_ms"], 500);
        assert_eq!(cash["evidence"]["stale_marks"], 0);
        // No strategy run holds the options sleeve.
        assert_eq!(rows[1]["entries"]["status"], "standing_down");
        assert_eq!(rows[1]["entries"]["reason"], "no_strategy_run_here");
    }

    #[test]
    fn a_risk_latch_stands_every_sleeve_down_and_names_its_sleeve() {
        let rows = rows(
            &authority("run_a"),
            &book(),
            1_500,
            &run("run_a"),
            &json!({"enabled":true,"mode":"reducing","latch":{"reason":{"sleeve_loss":"options"}}}),
            "strategy_execution_active",
        )
        .unwrap();
        assert_eq!(rows[0]["entries"]["status"], "standing_down");
        assert_eq!(rows[0]["entries"]["reason"], "risk_reducing");
        assert_eq!(rows[0]["risk"]["latch"]["reason"]["sleeve_loss"], "options");
        // The same run opened the held lot, so nothing is inherited.
        assert_eq!(rows[0]["inherited_positions"], 0);
    }

    #[test]
    fn a_book_without_strategy_execution_says_entries_are_off() {
        let rows = rows(
            &authority("run_a"),
            &book(),
            1_500,
            &json!({"enabled":false}),
            &json!({"enabled":true,"mode":"active"}),
            "strategy_execution_off",
        )
        .unwrap();
        assert_eq!(rows[0]["entries"]["status"], "standing_down");
        assert_eq!(rows[0]["entries"]["reason"], "strategy_execution_off");
        assert_eq!(rows[0]["entries"]["writers"], json!([]));
    }

    #[test]
    fn a_halted_book_says_why_nothing_opens() {
        let mut p = book();
        p.halted = true;
        let rows = rows(
            &authority("run_a"),
            &p,
            1_500,
            &run("run_a"),
            &json!({"enabled":true,"mode":"halted"}),
            "risk_halted_protective_exits_only",
        )
        .unwrap();
        assert_eq!(rows[0]["entries"]["status"], "standing_down");
        assert_eq!(
            rows[0]["entries"]["reason"],
            "risk_halted_protective_exits_only"
        );
        assert_eq!(
            rows[1]["entries"]["reason"],
            "risk_halted_protective_exits_only"
        );
    }
}
