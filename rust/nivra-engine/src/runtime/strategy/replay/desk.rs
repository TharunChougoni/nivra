//! Grade two choices over one event stream. Warm the scanner and depth on
//! earlier receipts, then inject the same live book before the first event.
use super::{
    EventSource,
    leg::{Leg, Shared, Step, preflight},
    scan::Scan,
};
use crate::runtime::{
    Result,
    harness::research::backtest::comparison::{Plan, Window},
};
use nivra_core::{
    book::SleeveId,
    execution::{Portfolio, Scanner},
    finance::Amount,
};
use std::collections::BTreeMap;

pub(crate) fn grade_pair(
    plan: &Plan,
    window: &Window,
    manifest: &[u8],
    events: EventSource<'_>,
    opening: &Portfolio,
    stop: &dyn Fn() -> Option<&'static str>,
) -> Result<[Amount; 2]> {
    let identity = crate::strategy_archive::manifest_identity(manifest)?;
    let universe: BTreeMap<_, _> = identity
        .universe
        .into_iter()
        .map(|i| (i.key.clone(), i))
        .collect();
    if opening
        .positions
        .iter()
        .any(|(key, p)| p.sleeve == SleeveId::CashIntraday && !universe.contains_key(key))
    {
        return Err("desk_grade_held_outside_universe".into());
    }
    let mut check =
        crate::strategy_actions::EventCheck::new(identity.first_day, identity.last_day, &universe);
    let shared = Shared {
        worker_config: &plan.worker,
        manifest,
        capital: Some(plan.capital),
        costs: Some(plan.costs.clone()),
        execution: plan.execution.clone(),
        first_at_ms: window.from_ms,
    };
    let mut legs = Vec::new();
    for candidate in &plan.legs {
        let parameters = plan.parameters(candidate, window);
        let screen = preflight(&candidate.source, &parameters)?;
        legs.push(Leg::start(
            &candidate.source,
            parameters,
            screen,
            None,
            &shared,
        )?);
    }
    let mut scanner = Scanner::default();
    crate::strategy_archive::load_daily_volume_baselines(&mut scanner, manifest)?;
    let mut scan = Scan::new(scanner, &universe);
    let mut started = false;
    for event in events.events {
        if let Some(code) = stop() {
            return Err(code.into());
        }
        let event = event?;
        if event.at > window.to_ms {
            break;
        }
        check.event(&event)?;
        let scanned = scan.event(event)?;
        if !started && scanned.event.at >= window.from_ms {
            for leg in &mut legs {
                leg.portfolio = opening.clone();
            }
            started = true;
        }
        for leg in &mut legs {
            if let Step::Stop(code) = leg.advance(&scanned, &scan.scanner, &universe, stop)? {
                return Err(code.into());
            }
        }
    }
    if !started {
        return Err("desk_grade_no_receipts".into());
    }
    let equity = opening.sleeve_equity(SleeveId::CashIntraday)?;
    let mut nets = [Amount::ZERO; 2];
    for (net, leg) in nets.iter_mut().zip(&mut legs) {
        leg.finish_window(window.to_ms)?;
        *net = leg
            .portfolio
            .sleeve_equity(SleeveId::CashIntraday)?
            .checked_sub(equity)?;
    }
    Ok(nets)
}
