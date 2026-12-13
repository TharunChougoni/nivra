//! Entry authority, risk and holdings for the Overview sleeve rows.
use super::*;
use nivra_core::book::{PROTECTIVE_SWING_PLAN, SleeveId};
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
/// the book-wide entry gate. The swing sleeve's writer is the accepted
/// version whose rebalance plan is stored for `session`.
pub(in crate::runtime) fn rows(
    db: &Connection,
    p: &Portfolio,
    now: i64,
    session: chrono::NaiveDate,
    strategy: &Value,
    risk: &Value,
    entry_status: &str,
) -> Result<Value> {
    let mut rows = Vec::new();
    for view in p.sleeve_views()? {
        let receipt = sleeve_writer::read(db, view.sleeve)?;
        let owner = receipt.as_ref().and_then(Assignment::writer);
        let (run, idle) = match view.sleeve {
            SleeveId::CashIntraday | SleeveId::Options => {
                let projection = match view.sleeve {
                    SleeveId::Options => &strategy["options"],
                    _ => strategy,
                };
                let run =
                    strategy_run_writer(projection).filter(|run| owner == Some(run.id.as_str()));
                let idle = if entry_status == "strategy_execution_active" {
                    "no_strategy_run_here"
                } else {
                    entry_status
                };
                (run, idle)
            }
            SleeveId::CashSwing => {
                // A protective plan only sells: no version writes the sleeve.
                let plan = crate::runtime::swing::stored_plan(db, session)?;
                match plan {
                    Some(plan) if plan.strategy_id == PROTECTIVE_SWING_PLAN => {
                        (None, "swing_protective_exits")
                    }
                    plan => (
                        plan.map(|plan| {
                            let fallback_name = plan
                                .strategy_id
                                .strip_prefix(nivra_core::decision::FALLBACK_PREFIX)
                                .map(str::to_owned);
                            let basis = if fallback_name.is_some() {
                                "fallback"
                            } else {
                                "accepted"
                            };
                            Writer {
                                kind: "strategy_run",
                                id: plan.strategy_id,
                                basis: Some(basis.into()),
                                version: fallback_name,
                            }
                        }),
                        "no_swing_plan_today",
                    ),
                }
            }
        };
        let run = run.as_ref();
        let writer = run.map(Writer::json);
        let blocked = blocking_reason(p, risk, idle, writer.is_some());
        let status = if blocked.is_none() {
            "active"
        } else {
            "standing_down"
        };
        let inherited = run.map(|run| inherited_positions(p, view.sleeve, &run.id));
        // A sleeve row shows the latches that pause its own entries: book
        // latches and its own, never another sleeve's.
        let latches: Vec<Value> = risk["latches"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|latch| {
                latch["scope"] == "book" || latch["scope"]["sleeve"] == view.sleeve.as_str()
            })
            .cloned()
            .collect();
        let mode = if risk["mode"] == "reducing" && latches.is_empty() {
            json!("active")
        } else {
            risk["mode"].clone()
        };
        rows.push(json!({
            "sleeve": view.sleeve,
            "loss_room":p.sleeve_loss_room(view.sleeve)?,
            "capital": view.capital,
            "cash": view.cash,
            "equity": view.equity,
            "pnl": view.pnl,
            "exposure": view.exposure,
            "open_positions": view.open_positions,
            "evidence": p.sleeve_evidence(view.sleeve, now),
            "risk": {"enabled": risk["enabled"], "mode": mode, "latches": latches},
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
/// outrank the entry paths. With no writer, the sleeve's `idle` reason says
/// why.
fn blocking_reason(p: &Portfolio, risk: &Value, idle: &str, has_writer: bool) -> Option<String> {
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
    Some(idle.to_owned())
}

/// Held lots whose opening run is not `run`.
fn inherited_positions(p: &Portfolio, sleeve: SleeveId, run: &str) -> usize {
    p.positions
        .values()
        .filter(|position| position.sleeve == sleeve)
        .filter(|position| {
            nivra_core::decision::position_origin(p, position).is_some_and(|origin| origin != run)
        })
        .count()
}
