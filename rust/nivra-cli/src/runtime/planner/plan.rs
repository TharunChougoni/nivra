use super::*;
use nivra_core::execution::{ExitIntent, Instrument, Portfolio, Quote};
use nivra_core::finance::{Amount, CostOrder, FinancialError, Money, Price, Side};
use nivra_core::market::{OptionOrder, PaperMandate, Segment};
use nivra_core::sleeve::{self, HoldingRisk, SizingInput, Sleeve};
use serde_json::Value;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum PlanSide {
    Buy,
    Sell,
    #[serde(rename = "revise_exit")]
    ReviseExit,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Action {
    pub instrument_key: String,
    pub side: PlanSide,
    /// Required for a sell. A buy omits it and the sleeve policy sizes it; a
    /// fno-lane buy may name it, capped by the same policy.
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
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TradePlan {
    pub actions: Vec<Value>,
    pub stance: String,
    pub notes: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidate_reasons: Vec<CandidateReason>,
    /// Optional advisory acknowledgements of directive IDs delivered to decide.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directive_acknowledgements: Option<Vec<String>>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CandidateReason {
    pub instrument_key: String,
    pub reason: String,
}
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Verdict {
    pub index: usize,
    pub action: Option<Action>,
    pub units: u64,
    pub reason: String,
}
fn balanced_object_spans(raw: &str) -> Vec<(usize, usize)> {
    let bytes = raw.as_bytes();
    let mut spans = Vec::new();
    let mut stack = Vec::new();
    let mut in_string = false;
    let mut escape = false;
    for (index, byte) in bytes.iter().enumerate() {
        if in_string {
            if escape {
                escape = false;
            } else if *byte == b'\\' {
                escape = true;
            } else if *byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match *byte {
            b'"' => in_string = true,
            b'{' => stack.push(index),
            b'}' => {
                if let Some(start) = stack.pop() {
                    spans.push((start, index + 1));
                }
            }
            _ => {}
        }
    }
    spans
}
fn decode_plan(raw: &str) -> Option<Value> {
    let value = nivra_core::native::decode(raw.as_bytes()).ok()?;
    serde_json::from_value::<TradePlan>(value.clone()).ok()?;
    Some(value)
}
/// The whole document, or the last balanced object that is a trade plan.
/// Prose before the JSON object is kept out of schema validation.
pub(crate) fn plan_document(raw: &str) -> Result<Value> {
    let mut found = decode_plan(raw);
    if found.is_none() {
        for (start, end) in balanced_object_spans(raw) {
            if let Some(value) = decode_plan(&raw[start..end]) {
                found = Some(value);
            }
        }
    }
    found.ok_or_else(|| "planner_json_invalid".into())
}
/// Reserve sequential cash/units so individually valid actions cannot overspend together.
#[cfg(test)]
pub(crate) fn validate(
    raw: &str,
    p: &Portfolio,
    instruments: &[Instrument],
    now: i64,
) -> Result<Vec<Verdict>> {
    validate_for_decision(raw, p, instruments, now)
}
/// Validate an fno-lane plan's schema, sizing, cash and holdings.
pub(crate) fn validate_for_decision(
    raw: &str,
    p: &Portfolio,
    instruments: &[Instrument],
    now: i64,
) -> Result<Vec<Verdict>> {
    let decoded = plan_document(raw)?;
    let plan: TradePlan = serde_json::from_value(decoded).map_err(|_| "planner_schema_invalid")?;
    if plan.actions.len() > 200
        || plan.stance.len() > 256
        || plan.notes.len() > 8192
        || plan.candidate_reasons.len() > 200
        || plan.candidate_reasons.iter().any(|r| {
            r.instrument_key.is_empty()
                || r.instrument_key.len() > 256
                || r.reason.is_empty()
                || r.reason.len() > 2048
        })
    {
        return Err("planner_plan_bounds".into());
    }
    validate_actions_by(
        plan.actions,
        p,
        instruments,
        now,
        Proposer::Decision,
        &|_| None,
    )
}
/// The fno lane trades Nifty options; strategies own cash entries. True
/// when the plan would buy a cash name. Sells and exit revisions stay allowed.
pub(crate) fn buys_cash(verdicts: &[Verdict]) -> bool {
    verdicts.iter().filter_map(|v| v.action.as_ref()).any(|a| {
        matches!(a.side, PlanSide::Buy)
            && Segment::from_key(&a.instrument_key) != Some(Segment::NseFo)
    })
}
/// Who proposed the actions. A strategy never sizes its buys; the decision
/// lane may name units, which the sleeve policy caps.
#[derive(Clone, Copy)]
pub(crate) enum Proposer {
    Strategy,
    Decision,
}
/// The per-action half of [`validate`] for a strategy's actions: the same
/// schema, allowlist, sizing, cash and held-unit checks as a model plan. A buy
/// is sized against the displayed ask depth in `quotes`.
pub(crate) fn validate_actions(
    actions: Vec<Value>,
    p: &Portfolio,
    instruments: &[Instrument],
    now: i64,
    quotes: &BTreeMap<String, Quote>,
) -> Result<Vec<Verdict>> {
    validate_actions_by(actions, p, instruments, now, Proposer::Strategy, &|key| {
        quotes.get(key).map(|q| q.ask_units)
    })
}
/// Sleeve state a plan's earlier accepted actions have already used.
struct Reserved {
    cash: BTreeMap<Sleeve, Amount>,
    held: BTreeMap<String, ReservedPosition>,
}
#[derive(Default)]
struct ReservedPosition {
    risk: HoldingRisk,
    exit: ExitIntent,
    exiting: bool,
}
fn validate_actions_by(
    actions: Vec<Value>,
    p: &Portfolio,
    instruments: &[Instrument],
    now: i64,
    proposer: Proposer,
    ask_units: &dyn Fn(&str) -> Option<u64>,
) -> Result<Vec<Verdict>> {
    if actions.is_empty() {
        return Ok(Vec::new());
    }
    let costs = p.costs.clone().ok_or("paper_costs_required")?;
    costs.validate()?;
    let mut reserved = Reserved {
        cash: Sleeve::ALL
            .into_iter()
            .map(|s| Ok((s, p.sleeve_spendable_cash(s, now)?)))
            .collect::<Result<_>>()?,
        held: p
            .positions
            .iter()
            .map(|(k, v)| {
                Ok((
                    k.clone(),
                    ReservedPosition {
                        risk: p.holding_risk(v)?,
                        exit: v.exit_intent.clone().unwrap_or_default(),
                        exiting: v.exit_trigger.is_some(),
                    },
                ))
            })
            .collect::<Result<_>>()?,
    };
    Ok(actions
        .into_iter()
        .enumerate()
        .map(|(index, v)| {
            match check_action(v, p, instruments, now, proposer, ask_units, &mut reserved) {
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
                        | "sleeve_positions_full"
                        | "size_stop_not_below_price"
                        | "size_below_lot"
                        | "sleeve_cash_insufficient"
                        | "size_below_min_order"
                        | "sizing_policy_exceeded"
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
                        | "action_price_tick") => code.to_owned(),
                        _ => "action_arithmetic_invalid".into(),
                    },
                },
            }
        })
        .collect())
}
fn check_action(
    v: Value,
    p: &Portfolio,
    instruments: &[Instrument],
    now: i64,
    proposer: Proposer,
    ask_units: &dyn Fn(&str) -> Option<u64>,
    reserved: &mut Reserved,
) -> Result<(Action, u64)> {
    let a: Action = serde_json::from_value(v).map_err(|_| "action_schema")?;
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
    let held = reserved.held.get(&i.key);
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
        let held = reserved
            .held
            .get_mut(&i.key)
            .ok_or("action_revise_unheld")?;
        if let Some((old, stop)) = held.exit.stop.zip(exit.stop)
            && stop < old
        {
            let sleeve = Sleeve::of_key(&i.key);
            let policy = p
                .sizing
                .as_ref()
                .ok_or("action_sizing_policy_missing")?
                .get(sleeve);
            let costs = p.fee_policy(&i.key).map_err(|_| "action_fee_schedule")?;
            let fill = Portfolio::execution_with_costs(stop, i.tick, false, &costs)?;
            if !held.risk.fits_stop(
                policy,
                p.sleeve_equity(sleeve)?,
                Amount::from_integer(1),
                fill,
                &costs,
                i.cost_class(),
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
    let fees = p.fee_policy(&i.key).map_err(|_| "action_fee_schedule")?;
    let option = p.option_contract(&i.key);
    if is_fo && option.is_none() {
        return Err("action_option_scope".into());
    }
    let sleeve = Sleeve::of_key(&i.key);
    let units = if buy {
        let stop = exit.stop.ok_or("action_stop_required")?;
        if matches!(proposer, Proposer::Strategy) && a.units.is_some() {
            return Err("action_strategy_buy_units".into());
        }
        let policy = p
            .sizing
            .as_ref()
            .ok_or("action_sizing_policy_missing")?
            .get(sleeve);
        let opened = reserved
            .held
            .keys()
            .filter(|key| Sleeve::of_key(key) == sleeve)
            .count();
        let input = SizingInput {
            sleeve_equity: p.sleeve_equity(sleeve)?,
            sleeve_cash: reserved.cash[&sleeve],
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
            class: i.cost_class(),
            conviction: a.conviction.unwrap_or(Amount::from_integer(1)),
        };
        sleeve::size(policy, &input, a.units)?.map_err(|refusal| refusal.code())?
    } else {
        a.units.ok_or("action_sell_units")?
    };
    if units == 0 {
        return Err("action_zero_units".into());
    }
    if let Some(contract) = option {
        let catalog = p.options.as_ref().ok_or("action_option_scope")?;
        let order = OptionOrder {
            contract,
            buy,
            units,
            held_units: held.map_or(0, |held| held.risk.units),
            today: catalog.session,
        };
        PaperMandate::NiftyOptionLong
            .admit_option(&order, &catalog.mandate())
            .map_err(option_action_reason)?;
    }
    if buy {
        let notional = max_price
            .amount()
            .checked_mul(Amount::from_unsigned(units))?;
        let cost = notional.checked_add(
            fees.charge(CostOrder::delivery(
                Side::Buy,
                i.cost_class(),
                Money::try_from(notional)?,
            ))?
            .amount(),
        )?;
        let cash = reserved.cash.get_mut(&sleeve).ok_or("action_sleeve")?;
        *cash = cash.checked_sub(cost)?;
        let held = reserved.held.entry(i.key.clone()).or_default();
        held.risk = held.risk.add(units, cost)?;
        held.exit = exit;
    } else {
        let held = reserved.held.get_mut(&i.key).ok_or("action_sell_unheld")?;
        held.risk.units = held
            .risk
            .units
            .checked_sub(units)
            .ok_or("action_sell_units")?;
        // Reserve the remaining basis conservatively until the sell actually fills.
        if held.risk.units == 0 {
            reserved.held.remove(&i.key);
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
