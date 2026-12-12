use super::{
    CurrentReceipt, Intent, PlanSide, Proposer, ReceiptPolicy, revalidate_quotes, validate_actions,
};
use crate::book::SleeveId;
use crate::execution::{Fill, Instrument, PlanOrder, Portfolio, Position, Quote, Refused, Result};
use crate::finance::Price;
use crate::market::Segment;
use crate::time::{ExchangeDate, Timestamp};
use serde::Serialize;
use std::collections::BTreeMap;
use std::ops::Range;

/// Identity of a strategy call within a book. The original observation
/// includes the clock, instruments, receipt identities, depth and book view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StrategyCommitId {
    pub run: String,
    pub observation_sha256: String,
}

impl StrategyCommitId {
    pub fn new(run: String, observation: &[u8]) -> Self {
        Self {
            run,
            observation_sha256: crate::replay::digest(observation),
        }
    }
}

/// The effective instrument terms of one sleeve, as one worker call saw them
/// on its session.
pub struct SleeveMaster<'a> {
    sleeve: SleeveId,
    session: ExchangeDate,
    instruments: &'a [Instrument],
    revision: String,
}

impl<'a> SleeveMaster<'a> {
    pub fn at(
        sleeve: SleeveId,
        observed_at_ms: i64,
        instruments: &'a [Instrument],
    ) -> Result<Self> {
        let session = Timestamp::from_epoch_millis(observed_at_ms)?.ist_date();
        let mut ordered = BTreeMap::new();
        for instrument in instruments {
            if Segment::from_key(&instrument.key) != Some(sleeve.segment())
                || ordered
                    .insert(instrument.key.as_str(), instrument)
                    .is_some()
            {
                return Err("sleeve_master_instrument_invalid".into());
            }
        }
        let revision = crate::replay::digest(&serde_json::to_vec(&(session, ordered))?);
        Ok(Self {
            sleeve,
            session,
            instruments,
            revision,
        })
    }

    pub fn revision(&self) -> &str {
        &self.revision
    }
}

pub struct SleeveDecision<'a> {
    pub book: Portfolio,
    pub master: SleeveMaster<'a>,
    pub observed_quotes: BTreeMap<String, Quote>,
    pub intents: Vec<Intent>,
    pub run: &'a str,
    pub buy_gate: Option<&'static str>,
    pub decision_at_ms: i64,
    pub receipt_policy: ReceiptPolicy,
}

pub struct SleeveOutcome {
    pub book: Portfolio,
    pub quotes: BTreeMap<String, Quote>,
    pub actions: Vec<ActionResult>,
    pub master_revision: String,
    fills: Range<usize>,
}

impl SleeveOutcome {
    pub fn fills(&self) -> &[Fill] {
        &self.book.fills[self.fills.clone()]
    }
}

impl SleeveDecision<'_> {
    /// Apply the frozen intents to the current book and quote depth. Adapters
    /// publish the returned transition only after their commit succeeds.
    pub fn evaluate<'a>(
        self,
        current: impl Fn(&str) -> Option<CurrentReceipt<'a>>,
        gate_clock: &dyn Fn() -> i64,
    ) -> Result<SleeveOutcome> {
        if Timestamp::from_epoch_millis(self.decision_at_ms)?.ist_date() != self.master.session {
            return Err("sleeve_master_session_changed".into());
        }
        let mut book = self.book;
        let mut quotes = self.observed_quotes;
        revalidate_quotes(
            &mut quotes,
            current,
            self.decision_at_ms,
            self.receipt_policy,
        );
        let before = book.fills.len();
        let actions = apply_actions(
            self.master.sleeve,
            &mut book,
            gate_clock,
            &mut quotes,
            self.master.instruments,
            self.intents,
            self.run,
            self.buy_gate,
        )?;
        if !actions.is_empty() {
            if !book.closed {
                book.risk_evaluate(gate_clock())?;
            }
            book.reconcile()?;
        }
        let fills = before..book.fills.len();
        Ok(SleeveOutcome {
            book,
            quotes,
            actions,
            master_revision: self.master.revision,
            fills,
        })
    }
}

/// What became of one action, in output order.
#[derive(Clone, Debug, Serialize)]
pub struct ActionResult {
    pub index: usize,
    pub key: Option<String>,
    pub side: Option<&'static str>,
    pub units: u64,
    /// `filled`, `exit_revised` or the refusal code.
    pub outcome: String,
    /// The limit a buy or sell carried.
    #[serde(skip)]
    pub max_price: Option<Price>,
    /// The execution gate's refusal with the numbers its check used.
    #[serde(skip)]
    pub refused: Option<Refused>,
    #[serde(skip)]
    pub gate_at_ms: Option<i64>,
}

impl ActionResult {
    /// A buy refused only because the sleeve has no room for it: every slot
    /// is taken, the cash left cannot pay for a minimum order, or the risk
    /// budget or the daily loss room is spent. A full sleeve refuses these on
    /// every call until an exit frees room, so they say nothing about the
    /// strategy.
    pub fn capacity_refusal(&self) -> bool {
        self.side == Some("buy") && is_capacity_outcome(&self.outcome)
    }
}

/// An outcome that refuses a buy only because the sleeve has no room for it.
pub fn is_capacity_outcome(outcome: &str) -> bool {
    matches!(
        outcome,
        "sleeve_positions_full"
            | "sleeve_cash_insufficient"
            | "size_below_min_order"
            | "sizing_policy_exceeded"
            | "sleeve_loss_room_insufficient"
            | "insufficient_cash"
    )
}

fn side_name(side: &PlanSide) -> &'static str {
    match side {
        PlanSide::Buy => "buy",
        PlanSide::Sell => "sell",
        PlanSide::ReviseExit => "revise_exit",
    }
}

pub fn position_origin<'a>(portfolio: &'a Portfolio, position: &'a Position) -> Option<&'a str> {
    position.strategy_origin.as_deref().or_else(|| {
        portfolio
            .opening_decision(&position.instrument.key)
            .filter(|id| is_strategy_run(id))
    })
}

pub const FALLBACK_PREFIX: &str = "fallback:";

pub fn is_strategy_run(decision_id: &str) -> bool {
    decision_id.starts_with(FALLBACK_PREFIX) || crate::hash::is_sha256_hex_any_case(decision_id)
}

/// Validate the actions with the planner's checks, then execute each accepted
/// one through the shared execution gate, as the paper controller executes a
/// saved plan. A fill consumes depth from `quotes`, so a later action on the
/// same receipt cannot reuse it. `decision` is recorded on fills and exits.
/// `buy_gate` refuses new buys without touching protective exits.
#[allow(clippy::too_many_arguments)]
fn apply_actions(
    sleeve: SleeveId,
    portfolio: &mut Portfolio,
    clock: &dyn Fn() -> i64,
    quotes: &mut BTreeMap<String, Quote>,
    instruments: &[Instrument],
    actions: Vec<Intent>,
    decision: &str,
    buy_gate: Option<&'static str>,
) -> Result<Vec<ActionResult>> {
    let keys: Vec<Option<String>> = actions.iter().map(|intent| intent.key.clone()).collect();
    let sides: Vec<Option<&'static str>> = actions
        .iter()
        .map(|intent| intent.side().map(side_name))
        .collect();
    let verdicts = validate_actions(
        sleeve,
        actions,
        portfolio,
        instruments,
        clock(),
        Proposer::Strategy,
        &|key| quotes.get(key).map(|quote| quote.ask_units),
    )?;
    let mut results = Vec::with_capacity(verdicts.len());
    for verdict in verdicts {
        let key = keys[verdict.index].clone();
        if let Some(position) = key.as_ref().and_then(|key| portfolio.positions.get(key))
            && position_origin(portfolio, position).is_some_and(|origin| origin != decision)
        {
            results.push(ActionResult {
                index: verdict.index,
                key,
                side: verdict
                    .action
                    .as_ref()
                    .map(|action| side_name(&action.side)),
                units: 0,
                outcome: "strategy_position_inherited".into(),
                max_price: None,
                refused: None,
                gate_at_ms: None,
            });
            continue;
        }
        let Some(action) = verdict.action else {
            results.push(ActionResult {
                index: verdict.index,
                key,
                side: sides[verdict.index],
                units: 0,
                outcome: verdict.reason,
                max_price: None,
                refused: None,
                gate_at_ms: None,
            });
            continue;
        };
        let instrument = instruments
            .iter()
            .find(|i| i.key == action.instrument_key)
            .ok_or("strategy_instrument_missing")?;
        let side = side_name(&action.side);
        if matches!(action.side, PlanSide::Buy)
            && let Some(code) = buy_gate
        {
            results.push(ActionResult {
                index: verdict.index,
                key,
                side: Some(side),
                units: 0,
                outcome: code.into(),
                max_price: action.max_price,
                refused: None,
                gate_at_ms: None,
            });
            continue;
        }
        let mut refused = None;
        let mut gate_at_ms = None;
        let outcome = if matches!(action.side, PlanSide::ReviseExit) {
            if portfolio.revise_exit(clock(), instrument, &action.exit_intent, decision)? {
                "exit_revised"
            } else {
                "exit_revision_rejected"
            }
        } else if let Some(quote) = quotes.get_mut(&action.instrument_key) {
            let buy = matches!(action.side, PlanSide::Buy);
            let opens = buy && !portfolio.positions.contains_key(&instrument.key);
            let max_price = action
                .max_price
                .ok_or("strategy_action_max_price_missing")?;
            let now = clock();
            gate_at_ms = Some(now);
            let before = portfolio.fills.len();
            let order = PlanOrder {
                sleeve,
                buy,
                units: verdict.units,
                max_price,
                exit: action.exit_intent,
                decision,
            };
            match portfolio.execute_plan(now, instrument, quote, order)? {
                Ok(()) => {
                    if opens {
                        portfolio
                            .positions
                            .get_mut(&instrument.key)
                            .ok_or("strategy_position_missing")?
                            .strategy_origin = Some(decision.into());
                    }
                    for fill in &portfolio.fills[before..] {
                        quote.consume(fill);
                    }
                    "filled"
                }
                Err(refusal) => {
                    let code = refusal.code();
                    refused = Some(refusal);
                    code
                }
            }
        } else {
            "quote_unavailable"
        };
        results.push(ActionResult {
            index: verdict.index,
            key,
            side: Some(side),
            units: verdict.units,
            outcome: outcome.into(),
            max_price: action.max_price,
            refused,
            gate_at_ms,
        });
    }
    Ok(results)
}
