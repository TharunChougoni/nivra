use crate::book::{Product, SleeveId};
use crate::execution::{ExitIntent, Instrument, Portfolio, Result};
use crate::finance::CostStack;
use crate::finance::{Amount, CostKind, CostOrder, FinancialError, Money, Price, Side};
use crate::market::{NiftyOptionMandate, OptionContract, OptionOrder, PaperMandate, Segment};
use crate::sleeve::{self, HoldingRisk, SizingInput, SizingPolicy};
use crate::time::ExchangeDate;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlanSide {
    Buy,
    Sell,
    #[serde(rename = "revise_exit")]
    ReviseExit,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Action {
    pub instrument_key: String,
    pub side: PlanSide,
    /// Required for a sell. A buy omits it and the sleeve policy sizes it; a
    /// saved plan's buy may name it, capped by the same policy.
    #[serde(default)]
    pub units: Option<u64>,
    /// Scales a buy's risk budget, in (0, 1]. Absent means 1.
    #[serde(default)]
    pub conviction: Option<Amount>,
    /// Required for buy/sell; absent for `revise_exit`.
    #[serde(default)]
    pub max_price: Option<Price>,
    pub rationale: String,
    pub exit_intent: ExitIntent,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Verdict {
    pub index: usize,
    pub action: Option<Action>,
    pub units: u64,
    pub reason: String,
}
/// Who proposed the actions. A strategy never sizes its buys; the decision
/// lane may name units, which the sleeve policy caps.
#[derive(Clone, Copy)]
pub enum Proposer {
    Strategy,
    Decision,
}
/// A decoded action and the submitted key, including when the action schema fails.
pub struct Intent {
    pub(super) key: Option<String>,
    action: Option<Action>,
}

impl Intent {
    pub(super) fn side(&self) -> Option<&PlanSide> {
        self.action.as_ref().map(|action| &action.side)
    }
}

impl From<Value> for Intent {
    fn from(value: Value) -> Self {
        Self {
            key: value["instrument_key"].as_str().map(str::to_owned),
            action: serde_json::from_value(value).ok(),
        }
    }
}

/// Refusals only a wrong script causes. The others say what the book could
/// hold or afford.
pub const CONTRACT_REFUSALS: [&str; 13] = [
    "action_schema",
    "action_allowlist",
    "action_bounds",
    "action_price_tick",
    "action_stop_required",
    "action_strategy_buy_units",
    "action_time_exit_expired",
    "action_sell_units",
    "action_sell_unheld",
    "action_zero_units",
    "action_revise_unheld",
    "action_revise_empty",
    "size_stop_not_below_price",
];

/// What the planner's action checks read of the book that trades for one
/// sleeve. The paper book fills it from its ledger; the option replay and the
/// option backtest fill it from their own books, so each judges an action by
/// the same rules. A plan's accepted actions use up its cash, loss room and
/// holdings, so a later action of the same plan sees them spent.
pub struct ActionBook<'a> {
    pub sleeve: SleeveId,
    /// The sleeve's spendable cash.
    pub cash: Amount,
    /// The sleeve's cash and its lots at their marks.
    pub equity: Amount,
    /// The sleeve's daily loss room less the stop loss of the plan's earlier
    /// buys. `None` where no daily loss latch can fire.
    pub loss_room: Option<Amount>,
    /// The sleeve's sizing policy, or why it has none.
    pub sizing: std::result::Result<&'a SizingPolicy, &'static str>,
    /// The fee policy of the sleeve's segment, when the book has one.
    pub fees: Option<CostStack>,
    pub options: Option<OptionScope<'a>>,
    /// The contract each held option lot recorded at entry. It comes before
    /// the catalog's.
    pub recorded: BTreeMap<&'a str, &'a OptionContract>,
    /// Every held lot of the book, in any sleeve, by instrument key.
    pub held: BTreeMap<String, HeldLot>,
}

/// The option catalog of the session an action trades in.
pub struct OptionScope<'a> {
    pub session: ExchangeDate,
    pub mandate: NiftyOptionMandate<'a>,
    pub contracts: &'a BTreeMap<String, OptionContract>,
}

/// One held lot as the action checks read it.
#[derive(Clone)]
pub struct HeldLot {
    pub sleeve: SleeveId,
    pub product: Product,
    pub risk: HoldingRisk,
    pub exit: ExitIntent,
    /// A protective exit fired and waits to fill.
    pub exiting: bool,
}

pub fn validate_actions(
    sleeve: SleeveId,
    actions: Vec<Intent>,
    p: &Portfolio,
    instruments: &[Instrument],
    now: i64,
    proposer: Proposer,
    ask_units: &dyn Fn(&str) -> Option<u64>,
) -> Result<Vec<Verdict>> {
    if actions.is_empty() {
        return Ok(Vec::new());
    }
    let costs = p.costs.as_ref().ok_or("paper_costs_required")?;
    costs.validate()?;
    let book = ActionBook {
        sleeve,
        cash: p.sleeve_spendable_cash(sleeve, now)?,
        equity: p.sleeve_equity(sleeve)?,
        loss_room: p.sleeve_loss_room(sleeve)?,
        sizing: p
            .sizing
            .as_ref()
            .ok_or("action_sizing_policy_missing")
            .and_then(|policies| policies.get(sleeve).ok_or("action_sleeve_unfunded")),
        fees: p.segment_fees(sleeve.segment()).ok(),
        options: p.options.as_ref().map(|catalog| OptionScope {
            session: catalog.session,
            mandate: catalog.mandate(),
            contracts: &catalog.contracts,
        }),
        recorded: p
            .positions
            .iter()
            .filter_map(|(key, held)| held.contract.as_ref().map(|c| (key.as_str(), c)))
            .collect(),
        held: p
            .positions
            .iter()
            .map(|(k, v)| {
                Ok((
                    k.clone(),
                    HeldLot {
                        sleeve: v.sleeve,
                        product: v.product,
                        risk: p.holding_risk(v)?,
                        exit: v.exit_intent.clone().unwrap_or_default(),
                        exiting: v.exit_trigger.is_some(),
                    },
                ))
            })
            .collect::<Result<_>>()?,
    };
    Ok(book.check(actions, instruments, now, proposer, ask_units))
}

impl<'a> ActionBook<'a> {
    /// Judge each action in order, as the planner judges a plan.
    pub fn check(
        mut self,
        actions: Vec<Intent>,
        instruments: &[Instrument],
        now: i64,
        proposer: Proposer,
        ask_units: &dyn Fn(&str) -> Option<u64>,
    ) -> Vec<Verdict> {
        actions
            .into_iter()
            .enumerate()
            .map(|(index, v)| {
                match check_action(v, &mut self, instruments, now, proposer, ask_units) {
                    Ok((a, units)) => Verdict {
                        index,
                        action: Some(a),
                        units,
                        reason: "accepted".into(),
                    },
                    Err(e) => Verdict {
                        index,
                        action: None,
                        units: 0,
                        reason: match e.to_string().as_str() {
                            code @ ("action_schema"
                            | "action_allowlist"
                            | "action_bounds"
                            | "action_time_exit_expired"
                            | "action_stop_required"
                            | "action_strategy_buy_units"
                            | "action_sizing_policy_missing"
                            | "action_sleeve_unfunded"
                            | "sleeve_positions_full"
                            | "size_stop_not_below_price"
                            | "size_below_lot"
                            | "sleeve_cash_insufficient"
                            | "size_below_min_order"
                            | "sizing_policy_exceeded"
                            | "sleeve_loss_room_insufficient"
                            | "action_zero_units"
                            | "action_sell_unheld"
                            | "action_sell_units"
                            | "action_index_untradeable"
                            | "protective_exit_pending"
                            | "action_revise_unheld"
                            | "action_revise_empty"
                            | "action_fee_schedule"
                            | "action_option_scope"
                            | "action_option_underlying"
                            | "action_option_quantity"
                            | "action_option_short_open"
                            | "action_option_expiry"
                            | "action_option_freeze"
                            | "action_price_tick"
                            | "action_sleeve_segment"
                            | "held_by_other_sleeve"
                            | "held_product_mismatch") => code.to_owned(),
                            _ => "action_arithmetic_invalid".into(),
                        },
                    },
                }
            })
            .collect()
    }

    /// The option contract of `key`: the held lot's recorded one, else the
    /// catalog's.
    fn contract(&self, key: &str) -> Option<&'a OptionContract> {
        self.recorded.get(key).copied().or_else(|| {
            self.options
                .as_ref()
                .and_then(|scope| scope.contracts.get(key))
        })
    }
}

fn check_action(
    v: Intent,
    book: &mut ActionBook<'_>,
    instruments: &[Instrument],
    now: i64,
    proposer: Proposer,
    ask_units: &dyn Fn(&str) -> Option<u64>,
) -> Result<(Action, u64)> {
    let a = v.action.ok_or("action_schema")?;
    let i = instruments
        .iter()
        .find(|i| i.key == a.instrument_key)
        .ok_or("action_allowlist")?;
    let revise = matches!(a.side, PlanSide::ReviseExit);
    if a.rationale.len() > 2048
        || (revise && (a.units.is_some() || a.max_price.is_some()))
        || (!matches!(a.side, PlanSide::Buy) && a.conviction.is_some())
        || a.conviction
            .is_some_and(|c| c <= Amount::ZERO || c > Amount::from_integer(1))
        || a.exit_intent.time.is_some_and(|t| t <= 0)
        || a.exit_intent
            .target
            .zip(a.exit_intent.stop)
            .is_some_and(|(t, s)| t <= s)
    {
        return Err("action_bounds".into());
    }
    let buy = matches!(a.side, PlanSide::Buy);
    let sleeve = book.sleeve;
    if Segment::from_key(&i.key) != Some(sleeve.segment()) {
        return Err("action_sleeve_segment".into());
    }
    let product = sleeve.entry_product();
    let held = book.held.get(&i.key);
    if let Some(held) = held {
        if held.sleeve != sleeve {
            return Err("held_by_other_sleeve".into());
        }
        if buy && held.product != product {
            return Err("held_product_mismatch".into());
        }
    }
    let exit = held.map_or_else(
        || a.exit_intent.clone(),
        |held| held.exit.merged(&a.exit_intent),
    );
    if (buy || revise) && !exit.valid_for(i.tick) {
        return Err("action_bounds".into());
    }
    if (buy || revise) && held.is_some_and(|held| held.exiting) {
        return Err("protective_exit_pending".into());
    }
    if revise {
        if a.exit_intent == ExitIntent::default() {
            return Err("action_revise_empty".into());
        }
        let held = book.held.get_mut(&i.key).ok_or("action_revise_unheld")?;
        if let Some((old, stop)) = held.exit.stop.zip(exit.stop)
            && stop < old
        {
            let policy = book.sizing?;
            let costs = book.fees.clone().ok_or("action_fee_schedule")?;
            let fill = Portfolio::execution_with_costs(stop, i.tick, false, &costs)?;
            if !held.risk.fits_stop(
                policy,
                book.equity,
                Amount::from_integer(1),
                fill,
                &costs,
                CostKind {
                    class: i.cost_class(),
                    settlement: held.product.settlement(),
                },
            )? {
                return Err("sizing_policy_exceeded".into());
            }
        }
        held.exit = exit;
        return Ok((a, 0));
    }
    if buy && exit.time.is_some_and(|time| time <= now) {
        return Err("action_time_exit_expired".into());
    }
    let max_price = a.max_price.ok_or("action_bounds")?;
    if !max_price.is_multiple_of(i.tick).unwrap_or(false) {
        return Err("action_price_tick".into());
    }
    // Segment identity is explicit: index keys are never tradeable, NSE_FO
    // keys need the bounded option catalog, and cash keeps the lot-1 path.
    let segment = Segment::from_key(&i.key);
    if segment == Some(Segment::NseIndex) {
        return Err("action_index_untradeable".into());
    }
    let is_fo = segment == Some(Segment::NseFo);
    let fees = book.fees.clone().ok_or("action_fee_schedule")?;
    let option = book.contract(&i.key);
    if is_fo && option.is_none() {
        return Err("action_option_scope".into());
    }
    let kind = CostKind {
        class: i.cost_class(),
        settlement: product.settlement(),
    };
    let units = if buy {
        let stop = exit.stop.ok_or("action_stop_required")?;
        if matches!(proposer, Proposer::Strategy) && a.units.is_some() {
            return Err("action_strategy_buy_units".into());
        }
        let policy = book.sizing?;
        let opened = book
            .held
            .values()
            .filter(|held| held.sleeve == sleeve)
            .count();
        let input = SizingInput {
            sleeve_equity: book.equity,
            sleeve_cash: book.cash,
            open_positions: u32::try_from(opened)?,
            opens_position: held.is_none(),
            held_value: max_price.amount().checked_mul(Amount::from_unsigned(
                held.map_or(0, |held| held.risk.units),
            ))?,
            held_risk: held.map_or_else(HoldingRisk::default, |held| held.risk),
            tick: i.tick,
            max_price,
            stop,
            ask_units: ask_units(&i.key).unwrap_or(u64::MAX),
            lot: option.map_or(1, |contract| contract.lot_size),
            costs: &fees,
            kind,
            conviction: a.conviction.unwrap_or(Amount::from_integer(1)),
            loss_room: book.loss_room,
        };
        sleeve::size(policy, &input, a.units)?.map_err(|refusal| refusal.code())?
    } else {
        a.units.ok_or("action_sell_units")?
    };
    if units == 0 {
        return Err("action_zero_units".into());
    }
    if let Some(contract) = option {
        let scope = book.options.as_ref().ok_or("action_option_scope")?;
        let order = OptionOrder {
            contract,
            buy,
            units,
            held_units: held.map_or(0, |held| held.risk.units),
            today: scope.session,
        };
        PaperMandate::NiftyOptionLong
            .admit_option(&order, &scope.mandate)
            .map_err(option_action_reason)?;
    }
    if buy {
        let notional = max_price
            .amount()
            .checked_mul(Amount::from_unsigned(units))?;
        let cost = notional.checked_add(
            fees.charge(CostOrder::of(Side::Buy, kind, Money::try_from(notional)?))?
                .amount(),
        )?;
        book.cash = book.cash.checked_sub(cost)?;
        if let Some(room) = book.loss_room.as_mut() {
            let stop = exit.stop.ok_or("action_stop_required")?;
            let stop_fill = Portfolio::execution_with_costs(stop, i.tick, false, &fees)?;
            let loss = HoldingRisk::default()
                .add(units, cost)?
                .loss_at_stop(stop_fill, &fees, kind)?;
            *room = room.checked_sub(loss)?.max(Amount::ZERO);
        }
        let held = book.held.entry(i.key.clone()).or_insert_with(|| HeldLot {
            sleeve,
            product,
            risk: HoldingRisk::default(),
            exit: ExitIntent::default(),
            exiting: false,
        });
        held.risk = held.risk.add(units, cost)?;
        held.exit = exit;
    } else {
        let held = book.held.get_mut(&i.key).ok_or("action_sell_unheld")?;
        held.risk.units = held
            .risk
            .units
            .checked_sub(units)
            .ok_or("action_sell_units")?;
        // Reserve the remaining basis conservatively until the sell actually fills.
        if held.risk.units == 0 {
            book.held.remove(&i.key);
        }
    }
    Ok((a, units))
}

fn option_action_reason(error: FinancialError) -> &'static str {
    match error {
        FinancialError::InvalidOptionMandate => "action_option_scope",
        FinancialError::OptionUnderlyingMismatch => "action_option_underlying",
        FinancialError::OptionQuantityGrid => "action_option_quantity",
        FinancialError::OptionShortOpen => "action_option_short_open",
        FinancialError::OptionExpiry => "action_option_expiry",
        FinancialError::OptionFreezeQuantity => "action_option_freeze",
        _ => "action_option_scope",
    }
}
