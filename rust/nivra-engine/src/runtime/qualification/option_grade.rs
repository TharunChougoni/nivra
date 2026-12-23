//! Both options legs see the same archived polls. Each has its own book,
//! remaining depth and VM. Earlier spot prints warm the opening range only.
use crate::runtime::{
    Result,
    options::{SpotQuote, strategy_view::OptionView},
    strategy::{self, Market, Observation, planner_actions},
    strategy_library::{reference, review},
    wide,
};
use nivra_core::{
    book::{OptionsAuthority, SessionSlot, SleeveId},
    decision::{
        CurrentReceipt, Intent, ProtectionReceipt, ReceiptPolicy, SleeveDecision, SleeveMaster,
        apply_protection_receipt,
    },
    execution::{Instrument, Portfolio, Scanner},
    feature_store::FeatureStore,
    finance::Amount,
    market::{InstrumentKind, MAX_FINANCIAL_AGE_MS, OptionCatalog, Segment},
    time::{ExchangeDate, ist_minute},
};
use nivra_luau::luau::action::ActionVm;
use nivra_store::{
    market_archive::options::OptionTape,
    research_memory::{DeskBasis, DeskGrade},
};
use std::collections::BTreeMap;
const SLEEVE: SleeveId = SleeveId::Options;

pub(crate) fn replay(
    c: &crate::runtime::Config,
    cfg: &crate::runtime::planner::PlannerConfig,
    basis: &mut DeskBasis,
    grade: &DeskGrade,
    slot: SessionSlot,
    tape: &OptionTape,
    stop: &dyn Fn() -> bool,
) -> Result<[Amount; 2]> {
    let session = ExchangeDate::from_date(tape.session)?;
    let masters: Vec<&nivra_store::market_archive::options::ContractMaster> =
        if !tape.masters.is_empty() {
            tape.masters.iter().map(|m| &m.master).collect()
        } else if let Some(master) = &tape.master {
            vec![master]
        } else {
            return Err("option_master_missing".into());
        };
    let future_master = masters.iter().rev().copied().find(|master| {
        master
            .contracts
            .iter()
            .any(|contract| contract.expiry > session)
    });
    let Some(master) = future_master else {
        let saw_expiry_day = masters.iter().any(|master| {
            master
                .contracts
                .iter()
                .any(|contract| contract.expiry == session)
        });
        return Err(if saw_expiry_day {
            "expiry_session"
        } else {
            "option_master_missing"
        }
        .into());
    };
    let first = master
        .contracts
        .iter()
        .filter(|c| c.expiry > session)
        .min_by_key(|c| c.expiry)
        .ok_or("option_master_missing")?;
    let catalog = OptionCatalog::try_new(
        session,
        &first.underlying_key,
        &first.underlying_symbol,
        first.expiry,
        master.spot.price,
        master
            .contracts
            .iter()
            .filter(|c| c.expiry == first.expiry)
            .cloned(),
    )?;
    let universe = catalog
        .contracts
        .values()
        .map(|c| {
            (
                c.key.clone(),
                Instrument {
                    key: c.key.clone(),
                    symbol: c.symbol.clone(),
                    series: if c.option == InstrumentKind::Call {
                        "CE"
                    } else {
                        "PE"
                    }
                    .into(),
                    tick: c.tick,
                    etf: false,
                },
            )
        })
        .collect();
    let p = &mut basis.portfolio;
    wide::attach_runtime_policies(c, p)?;
    p.options = Some(catalog);
    p.risk_policy = c.risk_policy_with_sleeves(cfg);
    let window = Window {
        library: crate::runtime::strategy_library::Library::at(
            crate::runtime::strategy_library::root(c)?,
        ),
        cfg,
        stop,
        grade,
        slot,
        tape,
        universe,
    };
    Ok([
        window.replay(p, grade.chosen.as_deref())?,
        window.replay(p, grade.incumbent.as_deref())?,
    ])
}

struct Window<'a> {
    library: crate::runtime::strategy_library::Library,
    cfg: &'a crate::runtime::planner::PlannerConfig,
    stop: &'a dyn Fn() -> bool,
    grade: &'a DeskGrade,
    slot: SessionSlot,
    tape: &'a OptionTape,
    universe: BTreeMap<String, Instrument>,
}
impl Window<'_> {
    fn replay(&self, opening: &Portfolio, id: Option<&str>) -> Result<Amount> {
        let mut vm = if let Some(id) = id {
            let (source, params) = if let Some(name) = id.strip_prefix("fallback:") {
                let r = reference::action(name).ok_or("strategy_fallback_invalid")?;
                (r.source.to_vec(), r.params)
            } else {
                let entry = self
                    .library
                    .options_entry_for_slot(self.slot, id)?
                    .ok_or("strategy_not_found")?;
                (
                    self.library.source_bytes(&entry.source_sha256)?,
                    entry.params,
                )
            };
            review::luau_static_check(&source).map_err(|_| "strategy_review_unsafe")?;
            Some(ActionVm::load(
                std::str::from_utf8(&source)?,
                &params.to_string(),
                self.cfg.effective_strategy_worker().budget(),
            )?)
        } else {
            None
        };
        let mut p = opening.clone();
        let mut bars = FeatureStore::new(Default::default())?;
        let mut scan = Scanner::default();
        let mut seen = false;
        let mut last_spot = None;
        let schedule = p.slot_schedule;
        let mut auth = p
            .options_authority
            .unwrap_or(OptionsAuthority::Idle { generation: 0 });
        for receipt in &self.tape.polls {
            let now = receipt.at_ms;
            if now >= self.grade.until_ms {
                break;
            }
            if (self.stop)() {
                return Err("strategy_replay_preempted".into());
            }
            let spot = receipt.poll.spot.as_ref().filter(|s| {
                s.source_ms <= s.receipt_ms
                    && s.receipt_ms <= now
                    && now - s.receipt_ms <= MAX_FINANCIAL_AGE_MS
            });
            if let Some(s) = spot
                && last_spot.is_none_or(|at| s.receipt_ms > at)
            {
                bars.observe(&s.key, s.price.amount().to_f64(), s.receipt_ms)?;
                last_spot = Some(s.receipt_ms);
            }
            if now < self.grade.from_ms {
                continue;
            }
            let minute = ist_minute(now);
            auth = auth.advance(&schedule, minute, now, p.sleeve_positions(SLEEVE) == 0);
            p.options_authority = Some(auth);
            let mut quotes = BTreeMap::new();
            for row in &receipt.poll.rows {
                let Some(q) = row
                    .quote
                    .as_ref()
                    .filter(|q| q.fresh(now, MAX_FINANCIAL_AGE_MS))
                else {
                    continue;
                };
                let key = &row.instrument_key;
                let sample = scan.samples.entry(key.clone()).or_default();
                if sample
                    .executable
                    .as_ref()
                    .is_some_and(|old| !q.clock().replaces(old.clock()))
                {
                    continue;
                }
                sample.open_interest = row.oi;
                sample.executable = Some(q.clone());
                quotes.insert(key.clone(), q.clone());
            }
            if quotes.is_empty() {
                continue;
            }
            let protected = apply_protection_receipt(
                &mut p,
                ProtectionReceipt {
                    session: self.tape.session,
                    at_ms: now,
                    expiry_cutoff_minute: None,
                },
                quotes,
            )?;
            for (key, q) in protected.remaining_quotes {
                scan.samples.entry(key).or_default().executable = Some(q);
            }
            if receipt.held || auth.may_enter(&schedule, minute) != Some(self.slot) {
                continue;
            }
            let Some(s) = spot else { continue };
            let spot = SpotQuote {
                key: s.key.clone(),
                price: s.price,
                source_at: s.source_ms,
                received_at: s.receipt_ms,
            };
            let catalog = p.options.as_ref().ok_or("option_master_missing")?;
            let view = OptionView::capture(catalog, &scan, &p, &spot, &bars, now)?;
            if view.chain.rows.is_empty() {
                continue;
            }
            seen = true;
            let Some(script) = vm.as_mut() else { continue };
            let quotes: BTreeMap<_, _> = view
                .chain
                .rows
                .iter()
                .map(|r| &r.instrument_key)
                .chain(
                    p.positions
                        .keys()
                        .filter(|key| self.universe.contains_key(*key)),
                )
                .filter_map(|k| {
                    strategy::selection::executable(&scan, k, now).map(|q| (k.clone(), q))
                })
                .collect();
            let fees = p.segment_fees(Segment::NseFo)?;
            let obs = Observation::new(
                now,
                Market::Options(&view),
                &quotes,
                &p,
                &self.universe,
                &fees,
            )?;
            let instruments = obs.instruments();
            let actions = planner_actions(script.on_observation(&obs.input)?, &instruments)?;
            let outcome = SleeveDecision {
                book: p,
                master: SleeveMaster::at(SLEEVE, now, &instruments)?,
                observed_quotes: quotes.clone(),
                intents: actions.into_iter().map(Intent::from).collect(),
                run: id.ok_or("strategy_not_found")?,
                buy_gate: None,
                decision_at_ms: now,
                receipt_policy: ReceiptPolicy::replay(),
            }
            .evaluate(
                |k| {
                    quotes.get(k).map(|quote| CurrentReceipt {
                        quote,
                        available_at_ms: quote.receipt,
                    })
                },
                &|| now,
            )?;
            p = outcome.book;
            for (key, q) in outcome.quotes {
                scan.samples.entry(key).or_default().executable = Some(q);
            }
        }
        if !seen {
            return Err("desk_grade_no_receipts".into());
        }
        Ok(p.sleeve_equity(SLEEVE)?
            .checked_sub(opening.sleeve_equity(SLEEVE)?)?)
    }
}
