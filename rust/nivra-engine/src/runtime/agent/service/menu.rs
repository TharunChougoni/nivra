//! Read all three sleeves through the same eligibility and scorecard boundary.
use super::{coordinator::Pass, rotation::targets};
use crate::runtime::{
    Result, autoresearch, decision_journal,
    strategy_library::{self, Library, choice},
    strategy_rotation,
};
use nivra_core::{book::SleeveId, sleeve::session_strategy_pnl};
use serde_json::{Value, json};

pub(super) fn read(pass: &Pass<'_>, trigger: &str) -> Result<Option<Value>> {
    let Some((sleeve, slot)) = targets(pass, trigger).into_iter().next() else {
        return Ok(None);
    };
    let c = pass.c;
    let policy = pass.cfg.sleeve_policy(sleeve)?.with_slot(slot);
    let library = Library::at(strategy_library::root(c)?);
    let choice = choice::choose(&library, &policy)?;
    let incumbent = choice.running.as_ref().map(|r| r.run_id());
    let scores =
        nivra_store::research_memory::Store::open_read_only(&autoresearch::research_root(c)?)?
            .scores(sleeve)?;
    let regime = pass.s.regime.as_ref().map(|r| r.label.as_str());
    let mut versions = Vec::new();
    match sleeve {
        SleeveId::CashIntraday => {
            for entry in choice.runnable(&library) {
                let report = library.report(entry)?;
                versions.push((
                    entry.strategy_id.clone(),
                    report["in_sample"].clone(),
                    json!({"window":report["holdout"],"summary":entry.summary}),
                ));
            }
        }
        SleeveId::CashSwing => {
            for entry in library.swing_entries()? {
                versions.push((
                    entry.strategy_id,
                    entry.summary.clone(),
                    entry.summary["holdout_max_drawdown_bps"].clone(),
                ));
            }
        }
        SleeveId::Options => {
            for entry in library.selectable_options(slot)? {
                versions.push((
                    entry.strategy_id,
                    entry.summary.clone(),
                    entry.summary["holdout"].clone(),
                ));
            }
        }
    }
    let fallback_names: Vec<String> = if sleeve == SleeveId::Options && slot.is_some() {
        strategy_library::reference::ranked_options_fallbacks(
            &policy.fallback,
            slot,
            c.sleeves.options.slot_schedule,
        )
        .into_iter()
        .map(|r| r.name.to_owned())
        .collect()
    } else {
        policy.fallback.clone()
    };
    versions.extend(
        fallback_names
            .into_iter()
            .map(|name| (format!("fallback:{name}"), Value::Null, Value::Null)),
    );
    let rungs = library.rungs()?;
    let forward = autoresearch::forward_status(c, None)?;
    let mut cards = Vec::new();
    for (id, backtest, holdout) in versions {
        if library.check_lane_choice(Some(&id), &policy).is_err() {
            continue;
        }
        let rows: Vec<_> = scores
            .iter()
            .rev()
            .filter(|r| r.version == id && r.slot == slot)
            .collect();
        let compact = |r: &&nivra_core::qualification::ScoreboardRow| {
            json!({
                "session": r.session, "net": r.net_pnl, "trades": r.trades,
                "drawdown_bps": r.drawdown_bps, "inconclusive": r.inconclusive,
                "failures": r.failures, "refusals": r.refusals,
            })
        };
        let recent: Vec<_> = rows.iter().take(10).map(compact).collect();
        let matched: Vec<_> = rows
            .iter()
            .filter(|r| regime.is_some_and(|tag| r.regime_tags.iter().any(|t| t == tag)))
            .take(10)
            .map(compact)
            .collect();
        let paper = session_strategy_pnl(&pass.s.portfolio, sleeve, i64::MIN, &id)?;
        // A fallback has no rung; a version in probation is still in its
        // forward test, offered because its arena has no eligible version.
        let rung = (!choice::is_fallback(&id)).then(|| rungs.rung(&id, sleeve, slot));
        let test = forward["forward_tests"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|t| t["strategy_id"] == id.as_str())
            .cloned();
        let reference = id
            .strip_prefix(strategy_library::reference::FALLBACK_PREFIX)
            .and_then(strategy_library::reference::action);
        let entry_window = reference
            .as_ref()
            .and_then(strategy_library::reference::ReferenceAction::entry_window)
            .map(|(first, last)| json!([first, last]));
        let stop_bps = reference
            .as_ref()
            .and_then(strategy_library::reference::ReferenceAction::stop_bps);
        let slot_dedicated = slot
            .zip(reference.as_ref())
            .map(|(s, r)| r.slot_dedicated(s, c.sleeves.options.slot_schedule));
        cards.push(json!({
            "strategy_id": id, "rung": rung, "entry_window": entry_window,
            "stop_bps": stop_bps, "slot_dedicated": slot_dedicated,
            "backtest": backtest, "holdout": holdout,
            "forward_test": test,
            "last_10": recent, "paper_net_to_date": paper, "same_regime": matched,
        }));
    }
    let today = decision_journal::strategy_results(
        pass.book,
        c,
        &pass.s.portfolio,
        incumbent.as_deref(),
        pass.s.now,
    )?
    .into_iter()
    .find(|r| Some(&r.strategy_id) == incumbent.as_ref());
    Ok(Some(
        json!({"sleeve":sleeve,"slot":slot,"incumbent":incumbent,"today":today,"scorecards":cards,"latest_cash_comparison":strategy_rotation::latest_comparison(c)}),
    ))
}
