//! The desk's counterfactual. Grade each applied choice up to the next
//! effective decision for that sleeve and slot, including host interventions.
use super::{Due, OptionTapeReader, Outcome, cash, swing};
use crate::runtime::{
    Result,
    autoresearch::cli::host_pressure,
    harness::research::{backtest::comparison, compute_slot},
    strategy_library::reference,
};
use chrono::NaiveDate;
use nivra_core::{
    book::{SessionSlot, SleeveId, SwingOpenRun, simulate_swing_open},
    finance::{Amount, Money},
    time::ist_midnight_ms,
};
use nivra_store::research_memory::{DecisionState, DeskBasis, DeskDecision, DeskGrade, Store};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn step(
    due: &Due<'_>,
    store: &Store,
    option_tape: OptionTapeReader<'_>,
) -> Result<Option<Outcome>> {
    let applied: Vec<_> = store
        .session_decisions(due.session)?
        .into_iter()
        .filter(|d| d.state == DecisionState::Applied)
        .collect();
    for (i, d) in applied.iter().enumerate() {
        if d.trigger.starts_with("host_") || store.grade(d.id)?.is_some() {
            continue;
        }
        if (due.stop)() || host_pressure() {
            return Ok(Some(Outcome::Wait("decision_preempted")));
        }
        let Some(_slot) = compute_slot(due.c)? else {
            return Ok(Some(Outcome::Wait("research_compute_busy")));
        };
        let next = applied[i + 1..]
            .iter()
            .find(|other| other.sleeve == d.sleeve && other.slot == d.slot);
        let mut basis = store.desk_basis(d.id)?;
        let at = |d: &DeskDecision| d.settled_ms.unwrap_or(d.created_ms);
        let from = basis.as_ref().map_or_else(|| at(d), |b| b.at_ms);
        let sleeve = d.sleeve.parse::<SleeveId>()?;
        let slot = d
            .slot
            .as_deref()
            .map(str::parse::<SessionSlot>)
            .transpose()?;
        let end = slot.map_or(due.c.execution.session_end_minute, |s| {
            due.c.sleeves.options.slot_schedule.window(s).flatten_at
        });
        let mut until = ist_midnight_ms(d.session) + i64::from(end) * 60000;
        if let Some(next) = next {
            until = until.min(
                store
                    .desk_basis(next.id)?
                    .map_or_else(|| at(next), |b| b.at_ms),
            );
        }
        let incumbent = basis.as_ref().and_then(|b| b.incumbent.clone());
        let action = if d.choice == incumbent {
            "keep"
        } else if d.choice.is_none() {
            "stand_down"
        } else {
            "switch"
        };
        let mut grade = DeskGrade {
            decision_id: d.id,
            session: d.session,
            action: action.into(),
            incumbent,
            chosen: d.choice.clone(),
            from_ms: from,
            until_ms: until,
            incumbent_net: None,
            chosen_net: None,
            advantage: None,
            verdict: "insufficient_evidence".into(),
            reason: None,
        };
        // A keep would replay the same version twice. Both replays of a
        // switch start from the same live book and pay their own fees, the
        // exits a switch causes included, so nothing more is charged.
        let pair = match basis.as_mut() {
            None => Err("desk_grade_basis_missing".into()),
            Some(_) if action == "keep" => Ok([Amount::ZERO; 2]),
            Some(_) if from >= until => Err("desk_grade_empty_window".into()),
            Some(b) => match sleeve {
                SleeveId::CashIntraday => intraday(due, b, &grade),
                SleeveId::CashSwing => swing_pair(due, b, &grade),
                SleeveId::Options => option_tape(due.session).and_then(|tape| {
                    super::option_grade::replay(
                        due.c,
                        due.cfg,
                        b,
                        &grade,
                        slot.ok_or("desk_grade_slot_missing")?,
                        &tape,
                        due.stop,
                    )
                }),
            },
        };
        if (due.stop)() || host_pressure() {
            return Ok(Some(Outcome::Wait("decision_preempted")));
        }
        match pair {
            Ok([chosen, prior]) => {
                if action != "keep" {
                    grade.chosen_net = Some(chosen);
                    grade.incumbent_net = Some(prior);
                }
                let delta = chosen.checked_sub(prior)?;
                grade.advantage = Some(delta);
                grade.verdict = match delta.cmp(&Amount::ZERO) {
                    std::cmp::Ordering::Greater => "better",
                    std::cmp::Ordering::Equal => "equal",
                    std::cmp::Ordering::Less => "worse",
                }
                .into();
            }
            Err(error) => {
                let code = crate::runtime::failure_code(error.as_ref());
                if super::transient(&code) || code == "strategy_replay_preempted" {
                    return Ok(Some(Outcome::Wait("desk_grade_waiting")));
                }
                grade.reason = Some(code);
            }
        }
        store.record_grade(&grade)?;
        return Ok(Some(Outcome::Scored("desk_grade")));
    }
    // Once every desk choice of the session is graded, the desk's record is
    // reported: a step of its own, so one cut off after the last grade (a
    // crash, a failed webhook) still reports on the next step.
    if let Some(last) = applied
        .iter()
        .rev()
        .find(|d| !d.trigger.starts_with("host_"))
        && !store.desk_reported(due.session)?
    {
        report(due, store, last.id)?;
        return Ok(Some(Outcome::Scored("desk_report")));
    }
    Ok(None)
}

/// Sessions with a comparable choice the desk is judged over.
const JUDGED_SESSIONS: u32 = 10;

/// The desk's record over its latest judged sessions through `through`.
struct Record {
    verdict: &'static str,
    sessions: usize,
    comparable: usize,
    net: Amount,
}

fn record(store: &Store, through: NaiveDate) -> Result<Record> {
    let comparable = store.comparable_grades(through, JUDGED_SESSIONS)?;
    let sessions = comparable
        .iter()
        .map(|g| g.session)
        .collect::<BTreeSet<_>>()
        .len();
    let mut net = Amount::ZERO;
    for delta in comparable.iter().filter_map(|g| g.advantage) {
        net = net.checked_add(delta)?;
    }
    let verdict = if sessions < JUDGED_SESSIONS as usize {
        "insufficient_evidence"
    } else if net < Amount::ZERO {
        "poor"
    } else {
        "satisfactory"
    };
    Ok(Record {
        verdict,
        sessions,
        comparable: comparable.len(),
        net,
    })
}

/// Note tonight's record, and alert the owner once when a losing streak
/// starts, not every night it lasts. The report is kept only after the
/// alert went out, so a failed webhook is retried, not lost.
fn report(due: &Due<'_>, store: &Store, decision_id: i64) -> Result<()> {
    let now = record(store, due.session)?;
    let before = match due.session.pred_opt() {
        Some(day) => record(store, day)?.verdict,
        None => "insufficient_evidence",
    };
    let alert = now.verdict == "poor" && before != "poor";
    let details = json!({"verdict":now.verdict,"sessions":now.sessions,"comparable":now.comparable,
        "net_advantage":now.net,"decision_id":decision_id,"alert":alert});
    crate::runtime::diagnostics::note(&due.c.directory, due.now, "desk_grade", details.clone());
    if alert {
        crate::alert::notify(
            due.c.alert_webhook_file.as_deref(),
            crate::alert::Event::DeskUnderperformance,
            Some(due.session),
            details,
        )
        .map_err(|_| "desk_grade_alert_failed")?;
    }
    store.record_desk_report(due.session, now.verdict, alert, due.now)?;
    Ok(())
}

fn intraday(due: &Due<'_>, basis: &mut DeskBasis, g: &DeskGrade) -> Result<[Amount; 2]> {
    let leg = |id: Option<&str>| -> Result<comparison::Leg> {
        let Some(id) = id else {
            return Ok(comparison::Leg {
                run_id: "stand_down".into(),
                source: b"function on_observation(obs) return {} end".to_vec(),
                params: json!({}),
                top_n: 20,
            });
        };
        if let Some(name) = id.strip_prefix("fallback:") {
            let r = reference::action(name).ok_or("strategy_fallback_invalid")?;
            return Ok(comparison::Leg {
                run_id: id.into(),
                source: r.source.to_vec(),
                params: r.params,
                top_n: 20,
            });
        }
        comparison::entry_leg(
            due.library,
            &due.library.get(id)?.ok_or("strategy_not_found")?,
        )
    };
    let settings = cash::settings(due.cfg).ok_or("candidate_strategy_disabled")?;
    let legs = vec![leg(g.chosen.as_deref())?, leg(g.incumbent.as_deref())?];
    let mut data = cash::data(due.c, due.session);
    data.cutoff_ms = g.until_ms - 1;
    let mut plan = comparison::plan(due.c, due.cfg, legs, data)?;
    plan.from_ms = Some(g.from_ms);
    plan.to_ms = Some(g.until_ms - 1);
    let opening = &mut basis.portfolio;
    crate::runtime::wide::attach_runtime_policies(due.c, opening)?;
    opening.settings.exit_policy = plan.exit_policy.clone();
    opening.risk_policy = plan.risk_policy.clone().map(|mut policy| {
        policy.sleeves = due.c.sleeves.limits();
        policy
    });
    let stop = comparison::wall_stop(settings, due.stop);
    comparison::grade_pair(due.c, settings, &plan, opening, &stop)
}

fn swing_pair(due: &Due<'_>, basis: &DeskBasis, g: &DeskGrade) -> Result<[Amount; 2]> {
    if g.from_ms >= due.opened_ms()
        || g.until_ms
            < ist_midnight_ms(due.session) + i64::from(due.c.execution.session_end_minute) * 60000
    {
        return Err("desk_grade_partial_swing".into());
    }
    let holdings: BTreeMap<_, _> = basis
        .portfolio
        .positions
        .iter()
        .filter(|(_, p)| p.sleeve == SleeveId::CashSwing)
        .map(|(k, p)| (k.clone(), p.units))
        .collect();
    let cash_paise = Money::try_from(
        basis
            .portfolio
            .sleeve_spendable_cash(SleeveId::CashSwing, due.opened_ms())?,
    )?
    .to_paise()
    .ok_or("swing_dry_run_invalid")?;
    let prior = cash::previous_trading_day(due.c, due.session);
    let orders = |id: Option<&str>, refused: bool| -> Result<Vec<_>> {
        let Some(id) = id else {
            // A stand-down sells the held lots. A sleeve still waiting for
            // its first choice leaves them alone.
            return if refused {
                Ok(
                    crate::runtime::swing::protective_plan(&basis.portfolio, due.session, prior)?
                        .map(|plan| plan.orders)
                        .unwrap_or_default(),
                )
            } else {
                Ok(Vec::new())
            };
        };
        if let Some(name) = id.strip_prefix("fallback:") {
            let reference = reference::swing(name).ok_or("strategy_swing_fallback_invalid")?;
            return Ok(crate::runtime::swing::generate_fallback_plan_from_archive(
                due.c,
                &reference,
                due.session,
                prior,
                &holdings,
            )?
            .orders);
        }
        let entry = due.library.swing_entry(id)?.ok_or("strategy_not_found")?;
        Ok(crate::runtime::swing::generate_plan_from_archive(
            due.c,
            &entry,
            due.session,
            prior,
            &holdings,
        )?
        .orders)
    };
    let chosen = orders(g.chosen.as_deref(), true)?;
    let incumbent = orders(g.incumbent.as_deref(), basis.prior_refused)?;
    let symbols: BTreeSet<_> = holdings
        .keys()
        .cloned()
        .chain(chosen.iter().chain(&incumbent).map(|o| o.symbol.clone()))
        .collect();
    let bars = swing::session_bars(due, prior, symbols.into_iter().collect())?;
    let run = |orders: &[_]| -> Result<Amount> {
        let result = simulate_swing_open(&SwingOpenRun {
            orders,
            holdings: &holdings,
            cash_paise,
            basis_close: &bars.basis_close,
            bars: &bars.session,
            costs: due.c.paper_costs.as_ref().ok_or("paper_costs_required")?,
            sale_credit_bps: due.c.sleeves.cash_swing.sale_credit_bps,
            max_shortfall_bps: due.c.sleeves.cash_swing.max_shortfall_bps,
        })
        .map_err(|_| "swing_dry_run_invalid")?;
        Ok(Amount::from_paise(result.net_paise()))
    };
    Ok([run(&chosen)?, run(&incumbent)?])
}
