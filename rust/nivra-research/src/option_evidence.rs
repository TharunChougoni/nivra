//! Option evidence replay: one options version over one slot of one session
//! the paper host recorded, on the live execution rules. One replay is one
//! scoreboard row, a shadow session toward the version's qualification for
//! its slot.
//!
//! The tape is the session's archived option polls, and each poll is one
//! step of the clock. The strategy sees the near-the-money chain of the
//! session's nearest expiry with the quotes that are still executable. Its
//! actions pass the live planner's checks (`ActionBook::check`) before any
//! fills, and a refusal that only a wrong script causes counts as the
//! strategy's failure, as `nivra strategy-check` counts it. A buy
//! fills at once at the recorded ask it was decided on and every sell at a
//! fresh recorded bid, both moved by the cost stack's slippage to the tick as
//! the paper book moves them, and every fill pays the options sleeve's fees.
//! Entries open only inside the slot's entry window, a held lot sells at its
//! stop, target or time as the paper book's protection does, and every lot
//! sells at the slot's flatten time. Sizing caps a buy at the sleeve's daily
//! loss room, measured from the sleeve's equity at the session open; once the
//! sleeve's loss passes its daily limit the latch refuses every later buy of
//! the session. The slot opens with the whole room: the book's earlier slots
//! that session ran other versions, so their loss is not this version's.
//!
//! Sells take the touch bid whatever its depth, and a session's spot bars are
//! built from the spot each poll carried, as a restarted host rebuilds them.
mod observe;
#[cfg(test)]
mod tests;

use crate::option_backtest::{Script, Strategy};
use chrono::NaiveDate;
use nivra_core::{
    book::{SessionSlot, SleeveId, SlotWindow},
    decision::{
        Action, ActionBook, CONTRACT_REFUSALS, HeldLot, Intent, OptionScope, PlanSide, Proposer,
        Verdict, is_capacity_outcome,
    },
    execution::{ExitIntent, Instrument, Portfolio, Quote},
    finance::{Amount, CostClass, CostOrder, CostStack, Money, Price, Side},
    market::{MAX_FINANCIAL_AGE_MS, NiftyOptionMandate, OptionContract},
    qualification::{Evidence, ScoreboardRow},
    risk::{Equity, SleeveSessionLoss},
    sleeve::{HoldingRisk, SizingPolicy},
    time::{ExchangeDate, ist_minute},
};
use nivra_luau::luau::action::{ActionBudget, ActionOutput, ActionSpotBar, planner_actions};
use nivra_store::market_archive::options::{OptionSpot, OptionTape};
use serde::Serialize;
use std::collections::BTreeMap;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// The options sleeve as the paper book runs it: its fees, sizing, opening
/// equity, daily loss limit, session open and the slot replayed.
#[derive(Clone, Debug)]
pub struct Policy {
    pub fees: CostStack,
    pub sizing: SizingPolicy,
    /// The sleeve's ledger equity when the session opened: the slot starts
    /// with it as cash, and the daily loss limit measures from it, as the
    /// paper book's sleeve baseline does.
    pub opening: Amount,
    /// The sleeve's daily loss limit, basis points of its session baseline.
    pub loss_bps: u32,
    pub session_start_minute: u32,
    pub slot: SlotWindow,
}

#[derive(Clone, Copy, Debug)]
pub struct Request<'a> {
    pub strategy: &'a Strategy,
    pub policy: &'a Policy,
    pub budget: ActionBudget,
}

/// What one version did on one slot of one session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Replay {
    pub session: NaiveDate,
    pub slot: SessionSlot,
    /// Why the session cannot judge the version; `None` when it can.
    pub inconclusive: Option<&'static str>,
    /// Strategy calls: one per observation of the chain.
    pub observations: u64,
    /// Actions the planner's checks judged.
    pub actions: u64,
    pub entries: u64,
    pub trades: u64,
    pub fees: Amount,
    /// After fees and slippage.
    pub net_pnl: Amount,
    pub max_drawdown_bps: u64,
    /// When the sleeve's daily loss latch fired.
    pub latched_at_ms: Option<i64>,
    /// Closed lots by what sold them.
    pub exits: BTreeMap<&'static str, u64>,
    /// Actions the book refused, by code.
    pub refusals: BTreeMap<String, u64>,
    /// Strategy call failures and actions only a wrong script sends, by code.
    pub failures: BTreeMap<String, u64>,
}

impl Replay {
    fn empty(session: NaiveDate, slot: SessionSlot) -> Self {
        Self {
            session,
            slot,
            inconclusive: None,
            observations: 0,
            actions: 0,
            entries: 0,
            trades: 0,
            fees: Amount::ZERO,
            net_pnl: Amount::ZERO,
            max_drawdown_bps: 0,
            latched_at_ms: None,
            exits: BTreeMap::new(),
            refusals: BTreeMap::new(),
            failures: BTreeMap::new(),
        }
    }

    /// The scoreboard row of `version` for this session and slot. A buy the
    /// sleeve had no room for counts neither as an action nor as a refusal,
    /// as in live strategy health.
    pub fn row(&self, version: &str, recorded_at_ms: i64) -> ScoreboardRow {
        let capacity: u64 = self
            .refusals
            .iter()
            .filter(|(code, _)| is_capacity_outcome(code))
            .map(|(_, count)| count)
            .sum();
        let refusals: u64 = self.refusals.values().sum();
        ScoreboardRow {
            version: version.to_owned(),
            sleeve: SleeveId::Options,
            slot: Some(self.slot),
            session: self.session,
            evidence: Evidence::OptionEvidence,
            net_pnl: self.net_pnl,
            trades: self.trades,
            drawdown_bps: self.max_drawdown_bps,
            actions: self.actions.saturating_sub(capacity),
            refusals: refusals - capacity,
            calls: self.observations,
            failures: self.failures.values().sum(),
            regime_tags: Vec::new(),
            inconclusive: self.inconclusive.map(str::to_owned),
            report_sha256: None,
            recorded_at_ms,
        }
    }
}

/// `price` in whole paise. A recorded price too large for that is
/// `option_evidence_price_range`.
fn paise(price: Price) -> Result<i64> {
    Ok(
        i64::try_from(price.amount().checked_floor_ratio(Amount::from_paise(1))?)
            .map_err(|_| "option_evidence_price_range")?,
    )
}

/// `amount` in whole paise, rounded up.
fn ceil_paise(amount: Amount) -> Result<i64> {
    let floor = i64::try_from(amount.checked_floor_ratio(Amount::from_paise(1))?)?;
    Ok(if Amount::from_paise(floor) < amount {
        floor + 1
    } else {
        floor
    })
}

fn units(count: u64) -> Amount {
    Amount::from_unsigned(count)
}

fn date(text: impl ToString) -> Result<NaiveDate> {
    Ok(text.to_string().parse()?)
}

fn future_contracts(
    master: &nivra_store::market_archive::options::ContractMaster,
    session: NaiveDate,
) -> Result<Option<(NaiveDate, BTreeMap<String, OptionContract>)>> {
    let mut expiry = None;
    for contract in &master.contracts {
        let day = date(contract.expiry)?;
        if day > session && expiry.is_none_or(|kept| day < kept) {
            expiry = Some(day);
        }
    }
    let Some(expiry) = expiry else {
        return Ok(None);
    };
    let contracts = master
        .contracts
        .iter()
        .filter(|c| date(c.expiry).is_ok_and(|day| day == expiry))
        .map(|c| (c.key.clone(), c.clone()))
        .collect();
    Ok(Some((expiry, contracts)))
}

/// Replay `request`'s version over its slot of `tape`'s session. A session
/// that cannot judge it (no master, only expiry-day masters, or no executable
/// chain inside the entry window) runs nothing and says why.
pub fn replay(tape: &OptionTape, request: &Request) -> Result<Replay> {
    let policy = request.policy;
    let mut out = Replay::empty(tape.session, policy.slot.slot);
    // Collect recorded masters in chronological order (falling back to single
    // `tape.master` for synthetic tapes that only populate `master`).
    let timeline: Vec<(i64, &nivra_store::market_archive::options::ContractMaster)> =
        if !tape.masters.is_empty() {
            tape.masters.iter().map(|m| (m.at_ms, &m.master)).collect()
        } else if let Some(master) = &tape.master {
            vec![(i64::MIN, master)]
        } else {
            out.inconclusive = Some("option_master_missing");
            return Ok(out);
        };
    let mut future_masters = Vec::new();
    let mut saw_expiry_day = false;
    for (at_ms, master) in &timeline {
        if let Some((expiry, contracts)) = future_contracts(master, tape.session)? {
            future_masters.push((*at_ms, expiry, contracts));
        } else if master
            .contracts
            .iter()
            .any(|c| date(c.expiry).is_ok_and(|day| day == tape.session))
        {
            saw_expiry_day = true;
        }
    }
    if future_masters.is_empty() {
        out.inconclusive = Some(if saw_expiry_day {
            "expiry_session"
        } else {
            "option_master_missing"
        });
        return Ok(out);
    }
    let active_master = |at_ms: i64| -> &(i64, NaiveDate, BTreeMap<String, OptionContract>) {
        future_masters
            .iter()
            .rev()
            .find(|(m_at, _, _)| *m_at <= at_ms)
            .unwrap_or(&future_masters[0])
    };
    let window = policy.slot;
    let covered = tape.polls.iter().any(|poll| {
        let (_, _, contracts) = active_master(poll.at_ms);
        !poll.held
            && poll.poll.spot.is_some()
            && (window.entry_from..window.entry_until).contains(&ist_minute(poll.at_ms))
            && poll.poll.rows.iter().any(|row| {
                contracts.contains_key(row.instrument_key.as_str())
                    && row
                        .quote
                        .as_ref()
                        .is_some_and(|q| q.fresh(poll.at_ms, MAX_FINANCIAL_AGE_MS))
            })
    });
    if !covered {
        out.inconclusive = Some("option_tape_missing");
        return Ok(out);
    }
    let (_, initial_expiry, initial_contracts) = &future_masters[0];
    let mut strikes: Vec<Price> = initial_contracts.values().map(|c| c.strike).collect();
    strikes.sort();
    strikes.dedup();
    let mut run = Run {
        request,
        session: ExchangeDate::from_date(tape.session)?,
        contracts: initial_contracts.clone(),
        strikes,
        expiry: *initial_expiry,
        days_to_expiry: (*initial_expiry - tape.session).num_days(),
        script: Script::new(
            &request.strategy.source,
            &request.strategy.params.to_string(),
            request.budget,
        ),
        quotes: BTreeMap::new(),
        open_interest: BTreeMap::new(),
        spot: None,
        spot_bars: Vec::new(),
        cash: policy.opening,
        held: BTreeMap::new(),
        entries_today: 0,
        last_exit_at_ms: None,
        realised_today: Amount::ZERO,
        peak: policy.opening,
        out,
    };
    let mut active_master_at = future_masters[0].0;
    for poll in &tape.polls {
        let clock = ist_minute(poll.at_ms);
        if clock >= window.flatten_at && run.held.is_empty() {
            break;
        }
        let (m_at, m_expiry, m_contracts) = active_master(poll.at_ms);
        if *m_at != active_master_at {
            active_master_at = *m_at;
            let mut next_contracts = m_contracts.clone();
            // Retain any contract currently held so exits keep their identity.
            for key in run.held.keys() {
                if !next_contracts.contains_key(key)
                    && let Some(existing) = run.contracts.get(key)
                {
                    next_contracts.insert(key.clone(), existing.clone());
                }
            }
            let mut next_strikes: Vec<Price> = next_contracts.values().map(|c| c.strike).collect();
            next_strikes.sort();
            next_strikes.dedup();
            run.contracts = next_contracts;
            run.strikes = next_strikes;
            run.expiry = *m_expiry;
            run.days_to_expiry = (*m_expiry - tape.session).num_days();
        }
        for row in &poll.poll.rows {
            if !run.contracts.contains_key(row.instrument_key.as_str()) {
                continue;
            }
            if let Some(quote) = &row.quote {
                run.quotes.insert(row.instrument_key.clone(), quote.clone());
            }
            if let Some(oi) = row.oi {
                run.open_interest.insert(row.instrument_key.clone(), oi);
            }
        }
        if let Some(spot) = &poll.poll.spot {
            run.spot_bar(spot)?;
        }
        run.protect(poll.at_ms, clock)?;
        run.evaluate(poll.at_ms)?;
        if !poll.held && (window.entry_from..window.flatten_at).contains(&clock) {
            run.observe(poll.at_ms, clock)?;
            run.evaluate(poll.at_ms)?;
        }
    }
    run.finish()
}

#[derive(Clone)]
struct Held {
    units: u64,
    entry_paise: i64,
    /// Turnover plus the buy fee.
    cost: Amount,
    buy_fee: Amount,
    mark: Price,
    marked_at: i64,
    exit: ExitIntent,
    /// The exit that fired and waits for a fresh bid.
    trigger: Option<&'static str>,
}

struct Run<'a> {
    request: &'a Request<'a>,
    session: ExchangeDate,
    contracts: BTreeMap<String, OptionContract>,
    strikes: Vec<Price>,
    expiry: NaiveDate,
    days_to_expiry: i64,
    script: Script,
    /// Each contract's newest recorded quote.
    quotes: BTreeMap<String, Quote>,
    open_interest: BTreeMap<String, u64>,
    spot: Option<OptionSpot>,
    spot_bars: Vec<ActionSpotBar>,
    cash: Amount,
    held: BTreeMap<String, Held>,
    entries_today: u64,
    last_exit_at_ms: Option<i64>,
    realised_today: Amount,
    peak: Amount,
    out: Replay,
}

fn bump(map: &mut BTreeMap<String, u64>, code: &str) {
    *map.entry(code.to_owned()).or_default() += 1;
}

impl<'a> Run<'a> {
    fn policy(&self) -> &'a Policy {
        self.request.policy
    }

    /// A refusal only a wrong script causes is the strategy's failure; any
    /// other is the book's refusal.
    fn refuse(&mut self, code: &str) {
        if CONTRACT_REFUSALS.contains(&code) {
            bump(&mut self.out.failures, code);
        } else {
            bump(&mut self.out.refusals, code);
        }
    }

    /// `key`'s quote when it is still executable at `at`.
    fn executable(&self, key: &str, at: i64) -> Option<Quote> {
        self.quotes
            .get(key)
            .filter(|q| q.fresh(at, MAX_FINANCIAL_AGE_MS) && q.bid <= q.ask)
            .cloned()
    }

    fn spot_bar(&mut self, spot: &OptionSpot) -> Result<()> {
        let price = paise(spot.price)?;
        let minute = i64::from(ist_minute(spot.receipt_ms));
        match self.spot_bars.last_mut() {
            Some(bar) if bar.minute == minute => {
                bar.high_paise = bar.high_paise.max(price);
                bar.low_paise = bar.low_paise.min(price);
                bar.close_paise = price;
            }
            Some(bar) if bar.minute > minute => {}
            _ => self.spot_bars.push(ActionSpotBar {
                minute,
                open_paise: price,
                high_paise: price,
                low_paise: price,
                close_paise: price,
            }),
        }
        self.spot = Some(spot.clone());
        Ok(())
    }

    /// Cash and every lot at its cost, and at its mark.
    fn equity(&self) -> Result<Equity> {
        let mut realised = self.cash;
        let mut marked = self.cash;
        for held in self.held.values() {
            realised = realised.checked_add(held.cost)?;
            marked = marked.checked_add(held.mark.amount().checked_mul(units(held.units))?)?;
        }
        Ok(Equity {
            realised,
            marked: Some(marked),
        })
    }

    fn session_loss(&self) -> Result<Option<SleeveSessionLoss>> {
        let policy = self.policy();
        SleeveSessionLoss::measure(
            Equity::settled(policy.opening),
            self.equity()?,
            policy.loss_bps,
        )
    }

    /// The sleeve as the planner's action checks read it: its cash, equity,
    /// loss room and held lots, on the session's option catalog.
    fn action_book(&self) -> Result<ActionBook<'_>> {
        let policy = self.policy();
        let underlying = self
            .contracts
            .values()
            .next()
            .ok_or("option_evidence_contracts_missing")?;
        Ok(ActionBook {
            sleeve: SleeveId::Options,
            cash: self.cash,
            equity: self.equity()?.observed(),
            loss_room: self
                .session_loss()?
                .map(SleeveSessionLoss::room)
                .transpose()?,
            sizing: Ok(&policy.sizing),
            fees: Some(policy.fees.clone()),
            options: Some(OptionScope {
                session: self.session,
                mandate: NiftyOptionMandate {
                    underlying_key: &underlying.underlying_key,
                    underlying_symbol: &underlying.underlying_symbol,
                },
                contracts: &self.contracts,
            }),
            recorded: BTreeMap::new(),
            held: self
                .held
                .iter()
                .map(|(key, held)| {
                    let lot = HeldLot {
                        sleeve: SleeveId::Options,
                        product: SleeveId::Options.entry_product(),
                        risk: HoldingRisk {
                            units: held.units,
                            cost: held.cost,
                        },
                        exit: held.exit.clone(),
                        exiting: held.trigger.is_some(),
                    };
                    (key.clone(), lot)
                })
                .collect(),
        })
    }

    /// Judge one call's actions with the live planner's checks, then take
    /// each accepted one through the execution gate in order.
    fn act(
        &mut self,
        outputs: Vec<ActionOutput>,
        shown: &[Instrument],
        at: i64,
        clock: u32,
    ) -> Result<()> {
        let intents = match planner_actions(outputs, shown) {
            Ok(values) => values.into_iter().map(Intent::from).collect(),
            Err(code) => {
                bump(&mut self.out.failures, code);
                return Ok(());
            }
        };
        let verdicts = self
            .action_book()?
            .check(intents, shown, at, Proposer::Strategy, &|key| {
                self.executable(key, at).map(|q| q.ask_units)
            });
        self.out.actions += verdicts.len() as u64;
        for Verdict {
            action,
            units,
            reason,
            ..
        } in verdicts
        {
            let Some(action) = action else {
                self.refuse(&reason);
                continue;
            };
            match action.side {
                PlanSide::Buy => match self.buy(&action, units, at, clock)? {
                    Ok(()) => {
                        self.out.entries += 1;
                        self.entries_today += 1;
                    }
                    Err(code) => self.refuse(code),
                },
                PlanSide::Sell => self.strategy_sell(&action, units, at)?,
                PlanSide::ReviseExit => {
                    if let Some(held) = self.held.get_mut(&action.instrument_key) {
                        held.exit = held.exit.merged(&action.exit_intent);
                    }
                }
            }
        }
        Ok(())
    }

    /// Track the drawdown and fire the sleeve's daily loss latch.
    fn evaluate(&mut self, at: i64) -> Result<()> {
        let marked = self.equity()?.observed();
        self.peak = self.peak.max(marked);
        if self.peak > Amount::ZERO {
            let drawdown = u64::try_from(
                self.peak
                    .checked_sub(marked)?
                    .checked_mul(Amount::from_integer(10_000))?
                    .checked_floor_ratio(self.peak)?,
            )?;
            self.out.max_drawdown_bps = self.out.max_drawdown_bps.max(drawdown);
        }
        if self.out.latched_at_ms.is_none()
            && self
                .session_loss()?
                .is_some_and(SleeveSessionLoss::breached)
        {
            self.out.latched_at_ms = Some(at);
        }
        Ok(())
    }

    /// Mark each lot at a fresh bid, then sell it at the slot's flatten time
    /// or when its stop, target or time is reached, in that order.
    fn protect(&mut self, at: i64, clock: u32) -> Result<()> {
        let flatten = clock >= self.policy().slot.flatten_at;
        let keys: Vec<String> = self.held.keys().cloned().collect();
        for key in keys {
            let quote = self.executable(&key, at);
            let held = self
                .held
                .get_mut(&key)
                .ok_or("option_evidence_held_missing")?;
            if let Some(q) = &quote {
                held.mark = q.bid;
                held.marked_at = q.oldest_clock();
            }
            if held.trigger.is_none() {
                let bid = quote.as_ref().map(|q| q.bid);
                let exit = &held.exit;
                held.trigger = if flatten {
                    Some("slot_end")
                } else if bid.zip(exit.stop).is_some_and(|(b, s)| b <= s) {
                    Some("stop")
                } else if bid.zip(exit.target).is_some_and(|(b, t)| b >= t) {
                    Some("target")
                } else if exit.time.is_some_and(|time| at >= time) {
                    Some("time")
                } else {
                    None
                };
            }
            if let (Some(reason), Some(q)) = (held.trigger, quote) {
                let count = held.units;
                self.sell(&key, count, q.bid, at, reason)?;
            }
        }
        Ok(())
    }

    /// Sell `count` units of `key` at `bid`, moved by the slippage. An
    /// option's fee comes out of its proceeds, never more than them; a part
    /// sale takes its share of the lot's cost.
    fn sell(
        &mut self,
        key: &str,
        count: u64,
        bid: Price,
        at: i64,
        reason: &'static str,
    ) -> Result<()> {
        let Some(held) = self.held.get_mut(key) else {
            return Ok(());
        };
        let count = count.min(held.units);
        let share = |amount: Amount| -> Result<Amount> {
            Ok(amount
                .checked_mul(units(count))?
                .checked_div(units(held.units))?)
        };
        let (cost, buy_fee) = (share(held.cost)?, share(held.buy_fee)?);
        held.units -= count;
        held.cost = held.cost.checked_sub(cost)?;
        held.buy_fee = held.buy_fee.checked_sub(buy_fee)?;
        if held.units == 0 {
            self.held.remove(key);
        }
        let tick = self.contracts[key].tick;
        let costs = &self.policy().fees;
        let price = Portfolio::execution_with_costs(bid, tick, false, costs)?;
        let proceeds = price.amount().checked_mul(units(count))?;
        let fee = costs
            .charge(CostOrder {
                side: Side::Sell,
                class: CostClass::Option,
                intraday: Money::try_from(proceeds)?,
                delivery: Money::ZERO,
            })?
            .amount()
            .min(proceeds);
        self.cash = self.cash.checked_add(proceeds)?.checked_sub(fee)?;
        let net = proceeds.checked_sub(fee)?.checked_sub(cost)?;
        self.realised_today = self.realised_today.checked_add(net)?;
        self.last_exit_at_ms = Some(at);
        self.out.trades += 1;
        *self.out.exits.entry(reason).or_default() += 1;
        self.out.fees = self.out.fees.checked_add(fee)?.checked_add(buy_fee)?;
        Ok(())
    }

    /// Sell the accepted units at a fresh bid, unless the price the slippage
    /// leaves is below the action's minimum.
    fn strategy_sell(&mut self, action: &Action, count: u64, at: i64) -> Result<()> {
        let key = action.instrument_key.as_str();
        let Some(q) = self.executable(key, at) else {
            self.refuse("quote_unavailable");
            return Ok(());
        };
        let price = Portfolio::execution_with_costs(
            q.bid,
            self.contracts[key].tick,
            false,
            &self.policy().fees,
        )?;
        if action.max_price.is_some_and(|minimum| price < minimum) {
            self.refuse("price_below_min");
            return Ok(());
        }
        self.sell(key, count, q.bid, at, "strategy_sell")
    }

    /// Fill `count` units of an accepted buy as the paper book's execution
    /// gate would, at the ask it was decided on.
    fn buy(
        &mut self,
        action: &Action,
        count: u64,
        at: i64,
        clock: u32,
    ) -> Result<std::result::Result<(), &'static str>> {
        let policy = self.request.policy;
        let slot = policy.slot;
        if !(slot.entry_from..slot.entry_until).contains(&clock) {
            return Ok(Err("options_slot_closed"));
        }
        if self.out.latched_at_ms.is_some() {
            return Ok(Err("sleeve_risk_reducing"));
        }
        let key = action.instrument_key.as_str();
        let Some(q) = self.executable(key, at).filter(|q| q.ask_units > 0) else {
            return Ok(Err("quote_unavailable"));
        };
        let price =
            Portfolio::execution_with_costs(q.ask, self.contracts[key].tick, true, &policy.fees)?;
        if action.max_price.is_none_or(|max_price| price > max_price) {
            return Ok(Err("price_above_max"));
        }
        if count > q.ask_units {
            return Ok(Err("insufficient_depth"));
        }
        let turnover = price.amount().checked_mul(units(count))?;
        let fee = policy
            .fees
            .charge(CostOrder::delivery(
                Side::Buy,
                CostClass::Option,
                Money::try_from(turnover)?,
            ))?
            .amount();
        let cost = turnover.checked_add(fee)?;
        if cost > self.cash {
            return Ok(Err("sleeve_cash_insufficient"));
        }
        self.cash = self.cash.checked_sub(cost)?;
        let held = self.held.entry(key.to_owned()).or_insert(Held {
            units: 0,
            entry_paise: 0,
            cost: Amount::ZERO,
            buy_fee: Amount::ZERO,
            mark: q.bid,
            marked_at: q.oldest_clock(),
            exit: ExitIntent::default(),
            trigger: None,
        });
        held.units += count;
        held.cost = held.cost.checked_add(cost)?;
        held.buy_fee = held.buy_fee.checked_add(fee)?;
        held.exit = held.exit.merged(&action.exit_intent);
        held.entry_paise = i64::try_from(
            held.cost
                .checked_sub(held.buy_fee)?
                .checked_floor_ratio(Amount::from_paise(1).checked_mul(units(held.units))?)?,
        )?;
        Ok(Ok(()))
    }

    /// Sell what the tape left held at its last mark, then report.
    fn finish(mut self) -> Result<Replay> {
        let at = self.last_exit_at_ms.unwrap_or_default();
        let left: Vec<(String, u64, Price)> = self
            .held
            .iter()
            .map(|(key, held)| (key.clone(), held.units, held.mark))
            .collect();
        for (key, count, mark) in left {
            self.sell(&key, count, mark, at, "session_close")?;
        }
        self.out.net_pnl = self.cash.checked_sub(self.policy().opening)?;
        Ok(self.out)
    }
}
