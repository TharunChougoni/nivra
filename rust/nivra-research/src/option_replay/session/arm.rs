use super::{
    ABI, PinnedRuleConfig, ReplayFill, ReplaySettlement, SessionArmReport, SessionPolicy,
    UnresolvedExit,
};
use crate::option_replay::{Result, SizedEntry, coverage::MandateSpec, quote_fresh_at, spot_fresh};
use chrono::NaiveDate;
use nivra_core::{
    autoresearch::ist_minute,
    decision::{
        CurrentReceipt, ProtectionReceipt, ReceiptInvalidation, ReceiptPolicy,
        apply_protection_receipt, close_portfolio, revalidate_quotes,
    },
    execution::{ExitIntent, Instrument, OptionSettlement, Portfolio, Quote},
    finance::{Amount, CostClass, FeeSchedule, Price},
    market::{
        InstrumentKind, NiftyOptionMandate, OptionContract, OptionOrder, PaperMandate, Segment,
    },
    sleeve::{Allocation, HoldingRisk, SizingInput, Sleeve, SleevePolicies, size},
    time::ExchangeDate,
};
use nivra_store::market_archive::options::{GateObservation, OptionPoll, OptionSpot};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone)]
pub(super) struct PendingEntry {
    pub decision_at: i64,
    pub instrument: Instrument,
    pub contract: OptionContract,
    pub observed_quote: Quote,
    pub units: u64,
    pub max_price: Price,
    pub exit_intent: ExitIntent,
    pub decision_id: String,
}

pub(super) struct ArmState {
    name: &'static str,
    pub book: Portfolio,
    starting_capital: Amount,
    latest_quotes: BTreeMap<String, Quote>,
    pending: Option<PendingEntry>,
    cooldown_until: i64,
    high_water: Amount,
    max_drawdown: Amount,
    pub signals_evaluated: usize,
    pub entries_opened: usize,
    pub duplicate_signals_refused: usize,
    partial_exit_fills: usize,
    closed_trades: usize,
    silent_held_polls: usize,
    pub gaps_while_holding: usize,
    delayed_refusals: BTreeMap<String, usize>,
    entry_refusals: BTreeMap<String, usize>,
    fills: Vec<ReplayFill>,
    settlement_records: Vec<ReplaySettlement>,
    last_unsettled_reason: Option<&'static str>,
}

impl ArmState {
    pub(super) fn new(name: &'static str, policy: &SessionPolicy) -> Result<Self> {
        let mut book = Portfolio::with_allocations(vec![Allocation {
            at_ms: 0,
            sleeve: Sleeve::Options,
            amount: policy.replay.capital,
            reason: ABI.into(),
        }]);
        book.model_led = true;
        book.costs = Some(policy.replay.fees.clone());
        book.fee_schedule = Some(
            FeeSchedule::new(policy.replay.fees.clone())
                .with_segment(Segment::NseFo, policy.replay.fees.clone()),
        );
        book.sizing = Some(SleevePolicies::funded(&book, |sleeve| {
            (sleeve == Sleeve::Options).then(|| policy.replay.sizing.clone())
        })?);
        book.settings.session_start_minute = policy.replay.session_start_minute;
        book.settings.session_end_minute = policy.replay.session_end_minute;
        Ok(Self {
            name,
            book,
            starting_capital: policy.replay.capital,
            latest_quotes: BTreeMap::new(),
            pending: None,
            cooldown_until: 0,
            high_water: policy.replay.capital,
            max_drawdown: Amount::ZERO,
            signals_evaluated: 0,
            entries_opened: 0,
            duplicate_signals_refused: 0,
            partial_exit_fills: 0,
            closed_trades: 0,
            silent_held_polls: 0,
            gaps_while_holding: 0,
            delayed_refusals: BTreeMap::new(),
            entry_refusals: BTreeMap::new(),
            fills: Vec::new(),
            settlement_records: Vec::new(),
            last_unsettled_reason: None,
        })
    }

    pub(super) fn start_session(&mut self) {
        self.book.closed = false;
        self.book.options = None;
        self.latest_quotes.clear();
        self.pending = None;
    }

    fn update_drawdown(&mut self) -> Result<()> {
        let equity = self.book.sleeve_equity(Sleeve::Options)?;
        if equity > self.high_water {
            self.high_water = equity;
        }
        let drawdown = self.high_water.checked_sub(equity)?;
        if drawdown > self.max_drawdown {
            self.max_drawdown = drawdown;
        }
        Ok(())
    }

    fn record_new_fills(
        &mut self,
        before_len: usize,
        before_positions: &BTreeSet<String>,
        at_ms: i64,
        cooldown_ms: i64,
    ) {
        for fill in &self.book.fills[before_len..] {
            let remaining = self
                .book
                .positions
                .get(&fill.instrument.key)
                .map_or(0, |pos| pos.units);
            if !fill.buy && remaining > 0 {
                self.partial_exit_fills += 1;
            }
            self.fills.push(ReplayFill {
                at_ms: fill.at,
                instrument_key: fill.instrument.key.clone(),
                buy: fill.buy,
                units: fill.units,
                price: fill.price,
                expected_price: fill.expected_price,
                fee: fill.fee,
                exit_reason: fill.exit_reason.map(|reason| reason.as_str()),
                quote_source_ms: fill.quote_clock.map(|clock| clock.source),
                quote_receipt_ms: fill.quote_clock.map(|clock| clock.receipt),
                partial_remaining_units: remaining,
            });
        }
        for key in before_positions {
            if !self.book.positions.contains_key(key) {
                self.closed_trades += 1;
                self.cooldown_until = self.cooldown_until.max(at_ms.saturating_add(cooldown_ms));
            }
        }
    }

    fn ingest_poll_quotes(&mut self, poll: &OptionPoll, at_ms: i64) -> BTreeMap<String, Quote> {
        let mut receipt_quotes = BTreeMap::new();
        for row in &poll.rows {
            let Some(quote) = &row.quote else {
                if self.book.positions.contains_key(&row.instrument_key) {
                    self.silent_held_polls += 1;
                }
                continue;
            };
            if quote.source <= 0 || quote.source > quote.receipt || quote.receipt > at_ms {
                continue;
            }
            match self.latest_quotes.get_mut(&row.instrument_key) {
                Some(existing) => {
                    if quote.clock().replaces(existing.clock()) {
                        *existing = quote.clone();
                    }
                }
                None => {
                    self.latest_quotes
                        .insert(row.instrument_key.clone(), quote.clone());
                }
            }
            if self.book.positions.contains_key(&row.instrument_key) {
                receipt_quotes.insert(row.instrument_key.clone(), quote.clone());
            }
        }
        for held_key in self.book.positions.keys() {
            if !poll.rows.iter().any(|row| &row.instrument_key == held_key) {
                self.silent_held_polls += 1;
            }
        }
        receipt_quotes
    }

    pub(super) fn apply_quote_protection(
        &mut self,
        session: NaiveDate,
        at_ms: i64,
        policy: &SessionPolicy,
        rule: &PinnedRuleConfig,
        poll: &OptionPoll,
    ) -> Result<()> {
        let receipt_quotes = self.ingest_poll_quotes(poll, at_ms);
        if self.book.positions.is_empty() && receipt_quotes.is_empty() {
            return Ok(());
        }
        let before_fills = self.book.fills.len();
        let before_positions: BTreeSet<String> = self.book.positions.keys().cloned().collect();
        let outcome = apply_protection_receipt(
            &mut self.book,
            ProtectionReceipt {
                session,
                at_ms,
                expiry_cutoff_minute: Some(policy.expiry_cutoff_minute),
            },
            receipt_quotes,
        )?;
        self.record_new_fills(before_fills, &before_positions, at_ms, rule.cooldown_ms);
        for (key, remaining) in outcome.remaining_quotes {
            if let Some(latest) = self.latest_quotes.get_mut(&key)
                && latest.clock() == remaining.clock()
            {
                *latest = remaining;
            }
        }
        self.update_drawdown()?;
        Ok(())
    }

    pub(super) fn flush_pending_before(
        &mut self,
        up_to_ms: i64,
        policy: &SessionPolicy,
        rule: &PinnedRuleConfig,
    ) -> Result<()> {
        let Some(pending) = self.pending.as_ref() else {
            return Ok(());
        };
        if pending.decision_at > up_to_ms {
            return Ok(());
        }
        let pending = self.pending.take().expect("checked pending");
        self.execute_pending(pending, policy, rule)
    }

    fn execute_pending(
        &mut self,
        pending: PendingEntry,
        policy: &SessionPolicy,
        rule: &PinnedRuleConfig,
    ) -> Result<()> {
        let key = pending.instrument.key.clone();
        let mut observed = BTreeMap::from([(key.clone(), pending.observed_quote.clone())]);
        let outcome = revalidate_quotes(
            &mut observed,
            |k| {
                self.latest_quotes.get(k).map(|quote| CurrentReceipt {
                    quote,
                    available_at_ms: quote.receipt,
                })
            },
            pending.decision_at,
            ReceiptPolicy::replay(),
        );
        let Some(revalidated) = observed.get(&key) else {
            let reason = match outcome.invalidated.get(&key) {
                Some(ReceiptInvalidation::Missing) => "quote_missing",
                Some(ReceiptInvalidation::UnavailableAtDecision) => "quote_unavailable_at_decision",
                Some(ReceiptInvalidation::Superseded) => "quote_superseded",
                Some(ReceiptInvalidation::Stale) => "stale_quote",
                None => "quote_unavailable",
            };
            bump(&mut self.delayed_refusals, reason);
            return Ok(());
        };
        if self.book.positions.contains_key(&key)
            || self.book.positions.len() >= policy.replay.sizing.max_positions as usize
        {
            self.duplicate_signals_refused += 1;
            bump(&mut self.delayed_refusals, "sleeve_positions_full");
            return Ok(());
        }
        if !self
            .book
            .options
            .as_ref()
            .is_some_and(|catalog| catalog.contract(&key) == Some(&pending.contract))
        {
            bump(&mut self.entry_refusals, "option_contract_invalid");
            return Ok(());
        }
        let before = self.book.fills.len();
        let before_positions: BTreeSet<String> = self.book.positions.keys().cloned().collect();
        match self.book.execute_plan(
            pending.decision_at,
            &pending.instrument,
            revalidated,
            true,
            pending.units,
            pending.max_price,
            pending.exit_intent,
            &pending.decision_id,
        )? {
            Ok(()) => {
                self.entries_opened += 1;
                if let Some(latest) = self.latest_quotes.get_mut(&key)
                    && latest.clock() == revalidated.clock()
                {
                    latest.ask_units = latest.ask_units.saturating_sub(pending.units);
                }
                self.record_new_fills(
                    before,
                    &before_positions,
                    pending.decision_at,
                    rule.cooldown_ms,
                );
                self.update_drawdown()?;
            }
            Err(refusal) => {
                bump(&mut self.entry_refusals, refusal.reason.code());
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_entry(
        &mut self,
        at_ms: i64,
        rule: &PinnedRuleConfig,
        contract: &OptionContract,
        quote: &Quote,
        sized: SizedEntry,
        exit_intent: ExitIntent,
        decision_id: &str,
    ) -> Result<()> {
        let instrument = contract_instrument(contract)?;
        let decision_at = at_ms.saturating_add(rule.decision_latency_ms);
        if rule.decision_latency_ms > 0 {
            self.pending = Some(PendingEntry {
                decision_at,
                instrument,
                contract: contract.clone(),
                observed_quote: quote.clone(),
                units: sized.units,
                max_price: sized.fill_price,
                exit_intent,
                decision_id: decision_id.to_owned(),
            });
            return Ok(());
        }
        let before = self.book.fills.len();
        let before_positions: BTreeSet<String> = self.book.positions.keys().cloned().collect();
        match self.book.execute_plan(
            at_ms,
            &instrument,
            quote,
            true,
            sized.units,
            sized.fill_price,
            exit_intent,
            decision_id,
        )? {
            Ok(()) => {
                self.entries_opened += 1;
                if let Some(latest) = self.latest_quotes.get_mut(&contract.key)
                    && latest.clock() == quote.clock()
                {
                    latest.ask_units = latest.ask_units.saturating_sub(sized.units);
                }
                self.record_new_fills(before, &before_positions, at_ms, rule.cooldown_ms);
                self.update_drawdown()?;
            }
            Err(refusal) => {
                bump(&mut self.entry_refusals, refusal.reason.code());
            }
        }
        Ok(())
    }

    pub(super) fn close_session(
        &mut self,
        day: ExchangeDate,
        spot: Option<&OptionSpot>,
        close_at_ms: i64,
        policy: &SessionPolicy,
        rule: &PinnedRuleConfig,
    ) -> Result<()> {
        if let Some(pending) = self.pending.take() {
            if pending.decision_at < close_at_ms {
                self.execute_pending(pending, policy, rule)?;
            } else {
                bump(&mut self.delayed_refusals, "outside_session");
            }
        }
        if !self.book.closed {
            let keys: Vec<String> = self
                .book
                .positions
                .keys()
                .filter(|key| Segment::from_key(key) == Some(Segment::NseFo))
                .cloned()
                .collect();
            let mut unsettled = Vec::new();
            for key in keys {
                let Some(contract) = self.book.option_contract(&key).cloned() else {
                    unsettled.push(key);
                    self.last_unsettled_reason
                        .get_or_insert("option_contract_unknown");
                    continue;
                };
                if contract.expiry > day {
                    continue;
                }
                if contract.expiry < day {
                    unsettled.push(key);
                    self.last_unsettled_reason
                        .get_or_insert("option_expiry_settlement_expiry_passed");
                    continue;
                }
                let Some(observed) = spot else {
                    unsettled.push(key);
                    self.last_unsettled_reason
                        .get_or_insert("option_expiry_settlement_underlying_unavailable");
                    continue;
                };
                match self.book.settle_expired_option(
                    close_at_ms,
                    &key,
                    day,
                    observed.price,
                    observed.receipt_ms,
                ) {
                    Ok(Some(settlement)) => {
                        self.closed_trades += 1;
                        self.settlement_records.push(replay_settlement(&settlement));
                    }
                    Ok(None) => {}
                    Err(_) => {
                        unsettled.push(key);
                        self.last_unsettled_reason
                            .get_or_insert("option_expiry_settlement_failed");
                    }
                }
            }
            if !unsettled.is_empty() {
                self.book.halted = true;
                self.book.health = "option_expiry_unsettled".into();
            }
            close_portfolio(&mut self.book);
            self.book.reconcile()?;
            self.update_drawdown()?;
        }
        Ok(())
    }

    pub(super) fn finish(self) -> Result<SessionArmReport> {
        self.book.reconcile()?;
        let ending_options_cash = self.book.sleeve_cash(Sleeve::Options)?;
        let equity_sleeve_cash = self.book.sleeve_cash(Sleeve::Cash)?;
        let total_fees = self
            .fills
            .iter()
            .map(|fill| fill.fee)
            .chain(self.settlement_records.iter().map(|s| s.fee))
            .try_fold(Amount::ZERO, |sum, fee| sum.checked_add(fee))?;
        let buy_fills = self.fills.iter().filter(|fill| fill.buy).count();
        let sell_fills = self.fills.len() - buy_fills;
        let unresolved_exits: Vec<UnresolvedExit> = self
            .book
            .positions
            .iter()
            .map(|(key, pos)| {
                let reason = if self.book.halted && self.book.health == "option_expiry_unsettled" {
                    self.last_unsettled_reason
                        .unwrap_or("option_expiry_unsettled")
                } else if pos.exit_trigger.is_some() {
                    "exit_triggered_without_executable_depth"
                } else {
                    "position_open_at_tape_end"
                };
                UnresolvedExit {
                    instrument_key: key.clone(),
                    units: pos.units,
                    entry_price: pos.entry,
                    expiry: self.book.option_contract(key).map(|c| c.expiry),
                    last_mark: pos.mark,
                    last_marked_at: pos.marked_at,
                    exit_trigger: pos.exit_trigger.map(|trigger| trigger.as_str().to_owned()),
                    reason,
                }
            })
            .collect();
        let resolved = unresolved_exits.is_empty();
        let net_pnl = resolved
            .then(|| ending_options_cash.checked_sub(self.starting_capital))
            .transpose()?;
        Ok(SessionArmReport {
            arm: self.name,
            starting_options_cash: self.starting_capital,
            ending_options_cash,
            equity_sleeve_cash,
            net_pnl,
            resolved,
            halted: self.book.halted,
            health: self.book.health,
            buy_fills,
            sell_fills,
            partial_exit_fills: self.partial_exit_fills,
            closed_trades: self.closed_trades,
            settlements: self.settlement_records.len(),
            total_fees,
            max_drawdown: self.max_drawdown,
            signals_evaluated: self.signals_evaluated,
            entries_opened: self.entries_opened,
            duplicate_signals_refused: self.duplicate_signals_refused,
            silent_held_polls: self.silent_held_polls,
            gaps_while_holding: self.gaps_while_holding,
            delayed_refusals: self.delayed_refusals,
            entry_refusals: self.entry_refusals,
            fills: self.fills,
            settlement_records: self.settlement_records,
            unresolved_exits,
        })
    }
}

struct RuleCandidate {
    distance: Amount,
    spread_ticks: u64,
    kind_rank: u8,
    key: String,
    contract: OptionContract,
    quote: Quote,
    sized: SizedEntry,
    exit_intent: ExitIntent,
}

impl RuleCandidate {
    fn rank_key(&self) -> (Amount, u64, u8, &str) {
        (self.distance, self.spread_ticks, self.kind_rank, &self.key)
    }
}

pub(super) fn evaluate_pinned_rule(
    arm: &mut ArmState,
    session_date: ExchangeDate,
    at_ms: i64,
    poll: &OptionPoll,
    policy: &SessionPolicy,
    rule: &PinnedRuleConfig,
) -> Result<()> {
    arm.signals_evaluated += 1;
    if let Some(reason) = entry_guard(arm, at_ms, policy, rule) {
        if matches!(reason, "pending_entry_active" | "sleeve_positions_full") {
            arm.duplicate_signals_refused += 1;
        }
        bump(&mut arm.entry_refusals, reason);
        return Ok(());
    }
    let Some(catalog) = arm
        .book
        .options
        .as_ref()
        .filter(|c| c.session == session_date)
    else {
        bump(&mut arm.entry_refusals, "option_master_unavailable");
        return Ok(());
    };
    let Some(spot) = poll.spot.as_ref() else {
        bump(&mut arm.entry_refusals, "spot_missing");
        return Ok(());
    };
    if !spot_fresh(spot, at_ms) {
        bump(&mut arm.entry_refusals, "spot_stale");
        return Ok(());
    }
    if spot.key != policy.mandate.underlying_key {
        bump(&mut arm.entry_refusals, "option_underlying_mismatch");
        return Ok(());
    }

    let decision_at = at_ms.saturating_add(rule.decision_latency_ms);
    let mut best: Option<RuleCandidate> = None;
    let mut first_blocker: Option<&'static str> = None;

    for contract in catalog.contracts.values() {
        if !rule.option_kind.matches(contract.option) {
            continue;
        }
        if let Err(reason) = admit_contract(session_date, &policy.mandate, contract) {
            first_blocker.get_or_insert(reason);
            continue;
        }
        let Some(row) = poll
            .rows
            .iter()
            .find(|row| row.instrument_key == contract.key)
        else {
            first_blocker.get_or_insert("option_quote_missing");
            continue;
        };
        let Some(quote) = row.quote.as_ref() else {
            first_blocker.get_or_insert("option_quote_missing");
            continue;
        };
        if !quote_fresh_at(quote, at_ms) {
            first_blocker.get_or_insert("stale_quote");
            continue;
        }
        if quote.ask <= quote.bid {
            first_blocker.get_or_insert("crossed_quote");
            continue;
        }
        let spread_ticks = spread_in_ticks(quote, contract.tick)?;
        if spread_ticks > rule.max_spread_ticks {
            first_blocker.get_or_insert("spread_too_wide");
            continue;
        }
        if quote.ask_units < contract.lot_size || quote.bid_units < contract.lot_size {
            first_blocker.get_or_insert("insufficient_depth");
            continue;
        }
        let (sized, exit_intent) = match size_and_exit_for_book(
            &arm.book,
            at_ms,
            policy,
            rule,
            contract,
            quote,
            decision_at,
        )? {
            Ok(pair) => pair,
            Err(reason) => {
                first_blocker.get_or_insert(reason);
                continue;
            }
        };
        let candidate = RuleCandidate {
            distance: abs_diff(contract.strike.amount(), spot.price.amount())?,
            spread_ticks,
            kind_rank: if contract.option == InstrumentKind::Call {
                0
            } else {
                1
            },
            key: contract.key.clone(),
            contract: contract.clone(),
            quote: quote.clone(),
            sized,
            exit_intent,
        };
        if best
            .as_ref()
            .is_none_or(|current| candidate.rank_key() < current.rank_key())
        {
            best = Some(candidate);
        }
    }

    let Some(winner) = best else {
        bump(
            &mut arm.entry_refusals,
            first_blocker.unwrap_or("no_eligible_contract"),
        );
        return Ok(());
    };
    let decision_id = format!("{}:{}", rule.rule_id, at_ms);
    arm.submit_entry(
        at_ms,
        rule,
        &winner.contract,
        &winner.quote,
        winner.sized,
        winner.exit_intent,
        &decision_id,
    )
}

pub(super) fn evaluate_frozen_gate(
    arm: &mut ArmState,
    session_date: ExchangeDate,
    at_ms: i64,
    gate: &GateObservation,
    policy: &SessionPolicy,
    rule: &PinnedRuleConfig,
) -> Result<()> {
    arm.signals_evaluated += 1;
    let Some(key) = gate
        .verdict
        .as_ref()
        .filter(|verdict| verdict["escalate"] == true)
        .and_then(|verdict| verdict.get("prospects"))
        .and_then(|prospects| prospects.get(0))
        .and_then(|row| row.get("instrument_key"))
        .and_then(|value| value.as_str())
    else {
        bump(&mut arm.entry_refusals, "no_prospect");
        return Ok(());
    };
    if let Some(reason) = entry_guard(arm, at_ms, policy, rule) {
        if matches!(reason, "pending_entry_active" | "sleeve_positions_full") {
            arm.duplicate_signals_refused += 1;
        }
        bump(&mut arm.entry_refusals, reason);
        return Ok(());
    }
    if arm.book.positions.contains_key(key) {
        arm.duplicate_signals_refused += 1;
        bump(&mut arm.entry_refusals, "position_already_open");
        return Ok(());
    }
    let Some(catalog) = arm
        .book
        .options
        .as_ref()
        .filter(|c| c.session == session_date)
    else {
        bump(&mut arm.entry_refusals, "option_master_unavailable");
        return Ok(());
    };
    let Some(spot) = gate.spot.as_ref() else {
        bump(&mut arm.entry_refusals, "spot_missing");
        return Ok(());
    };
    if !spot_fresh(spot, at_ms) {
        bump(&mut arm.entry_refusals, "spot_stale");
        return Ok(());
    }
    if spot.key != policy.mandate.underlying_key {
        bump(&mut arm.entry_refusals, "option_underlying_mismatch");
        return Ok(());
    }
    let Some(contract) = catalog.contract(key).cloned() else {
        bump(&mut arm.entry_refusals, "option_contract_missing");
        return Ok(());
    };
    if let Err(reason) = admit_contract(session_date, &policy.mandate, &contract) {
        bump(&mut arm.entry_refusals, reason);
        return Ok(());
    }
    let Some(candidate) = gate.candidates.iter().find(|row| row.instrument_key == key) else {
        bump(&mut arm.entry_refusals, "gate_candidate_missing");
        return Ok(());
    };
    if !candidate.tradable {
        bump(&mut arm.entry_refusals, "candidate_untradable");
        return Ok(());
    }
    let quote = &candidate.quote;
    if !quote_fresh_at(quote, at_ms) {
        bump(&mut arm.entry_refusals, "stale_quote");
        return Ok(());
    }
    if quote.ask < quote.bid {
        bump(&mut arm.entry_refusals, "crossed_quote");
        return Ok(());
    }
    let decision_at = at_ms.saturating_add(rule.decision_latency_ms);
    let (sized, exit_intent) = match size_and_exit_for_book(
        &arm.book,
        at_ms,
        policy,
        rule,
        &contract,
        quote,
        decision_at,
    )? {
        Ok(pair) => pair,
        Err(reason) => {
            bump(&mut arm.entry_refusals, reason);
            return Ok(());
        }
    };
    let decision_id = format!("frozen_gate:{at_ms}");
    arm.submit_entry(
        at_ms,
        rule,
        &contract,
        quote,
        sized,
        exit_intent,
        &decision_id,
    )
}

fn entry_guard(
    arm: &ArmState,
    at_ms: i64,
    policy: &SessionPolicy,
    rule: &PinnedRuleConfig,
) -> Option<&'static str> {
    if arm.book.halted || arm.book.stopped || arm.book.closed {
        return Some("book_unavailable");
    }
    if arm.pending.is_some() {
        return Some("pending_entry_active");
    }
    let open_options = arm
        .book
        .positions
        .keys()
        .filter(|key| Sleeve::of_key(key) == Sleeve::Options)
        .count();
    if open_options >= policy.replay.sizing.max_positions as usize {
        return Some("sleeve_positions_full");
    }
    if at_ms < arm.cooldown_until {
        return Some("cooldown_active");
    }
    let entry_end = policy
        .replay
        .session_end_minute
        .saturating_sub(rule.entry_cutoff_before_close_minutes);
    if !(policy.replay.session_start_minute..entry_end).contains(&ist_minute(at_ms)) {
        return Some("outside_entry_window");
    }
    None
}

fn admit_contract(
    session_date: ExchangeDate,
    mandate: &MandateSpec,
    contract: &OptionContract,
) -> std::result::Result<(), &'static str> {
    if contract.validate().is_err() {
        return Err("option_contract_invalid");
    }
    if mandate.require_weekly && !contract.weekly {
        return Err("option_contract_not_weekly");
    }
    PaperMandate::NiftyOptionLong
        .admit_option(
            &OptionOrder {
                contract,
                buy: true,
                units: contract.lot_size,
                held_units: 0,
                today: session_date,
            },
            &NiftyOptionMandate {
                underlying_key: &mandate.underlying_key,
                underlying_symbol: &mandate.underlying_symbol,
            },
        )
        .map_err(|_| "option_contract_invalid")
}

fn size_and_exit_for_book(
    book: &Portfolio,
    now: i64,
    policy: &SessionPolicy,
    rule: &PinnedRuleConfig,
    contract: &OptionContract,
    entry: &Quote,
    decision_at: i64,
) -> Result<std::result::Result<(SizedEntry, ExitIntent), &'static str>> {
    let tick = contract.tick;
    let fill_price = Portfolio::execution_with_costs(entry.ask, tick, true, &policy.replay.fees)?;
    let stop_factor = Amount::from_unsigned(u64::from(10_000 - rule.stop_bps))
        .checked_mul(Amount::parse("0.0001")?)?;
    let stop_ticks = entry
        .ask
        .amount()
        .checked_mul(stop_factor)?
        .checked_floor_ratio(tick.amount())?;
    let Ok(stop) = Price::try_from(
        tick.amount()
            .checked_mul(Amount::from_integer(i64::try_from(stop_ticks)?))?,
    ) else {
        return Ok(Err("size_stop_not_below_price"));
    };
    if stop >= entry.ask {
        return Ok(Err("size_stop_not_below_price"));
    }
    let target = match rule.target_bps {
        Some(bps) => {
            let factor = Amount::from_unsigned(u64::from(10_000 + bps))
                .checked_mul(Amount::parse("0.0001")?)?;
            let raw = entry.ask.amount().checked_mul(factor)?;
            let ticks = raw.checked_floor_ratio(tick.amount())?;
            let mut amt = tick
                .amount()
                .checked_mul(Amount::from_integer(i64::try_from(ticks)?))?;
            if amt < raw || amt <= entry.ask.amount() {
                amt = amt.checked_add(tick.amount())?;
            }
            Some(Price::try_from(amt)?)
        }
        None => None,
    };
    let exit_intent = ExitIntent {
        stop: Some(stop),
        target,
        time: rule.hold_ms.map(|hold| decision_at.saturating_add(hold)),
    };

    let open_positions = u32::try_from(
        book.positions
            .keys()
            .filter(|key| Sleeve::of_key(key) == Sleeve::Options)
            .count(),
    )?;
    let held = book.positions.get(&contract.key);
    let held_value = held.map_or(Ok(Amount::ZERO), |p| {
        p.mark.amount().checked_mul(Amount::from_unsigned(p.units))
    })?;
    let held_risk = held.map_or(Ok(HoldingRisk::default()), |p| book.holding_risk(p))?;
    let sleeve_cash = book.sleeve_spendable_cash(Sleeve::Options, now)?;
    let sleeve_equity = book.sleeve_equity(Sleeve::Options)?;
    let input = SizingInput {
        sleeve_equity,
        sleeve_cash,
        open_positions,
        opens_position: held.is_none(),
        held_value,
        held_risk,
        tick,
        max_price: fill_price,
        stop,
        ask_units: entry.ask_units,
        lot: contract.lot_size,
        costs: &policy.replay.fees,
        class: CostClass::Option,
        conviction: Amount::from_integer(1),
    };
    let units = match size(&policy.replay.sizing, &input, None)? {
        Ok(units) => units,
        Err(reason) => return Ok(Err(reason.code())),
    };
    Ok(Ok((
        SizedEntry {
            fill_price,
            stop,
            units,
        },
        exit_intent,
    )))
}

fn contract_instrument(contract: &OptionContract) -> Result<Instrument> {
    let series = match contract.option {
        InstrumentKind::Call => "CE",
        InstrumentKind::Put => "PE",
        _ => return Err("option_contract_invalid".into()),
    };
    Ok(Instrument {
        key: contract.key.clone(),
        symbol: contract.symbol.clone(),
        series: series.to_owned(),
        tick: contract.tick,
        etf: false,
    })
}

fn replay_settlement(settlement: &OptionSettlement) -> ReplaySettlement {
    ReplaySettlement {
        at_ms: settlement.at,
        instrument_key: settlement.instrument.key.clone(),
        expiry: settlement.expiry,
        units: settlement.units,
        underlying: settlement.underlying,
        underlying_receipt_ms: settlement.underlying_receipt,
        intrinsic: settlement.intrinsic,
        turnover: settlement.turnover,
        fee: settlement.fee,
        fee_capped_at_proceeds: settlement.fee_capped_at_proceeds,
        cash: settlement.cash,
    }
}

fn spread_in_ticks(quote: &Quote, tick: Price) -> Result<u64> {
    let diff = quote.ask.amount().checked_sub(quote.bid.amount())?;
    let ratio = diff.checked_floor_ratio(tick.amount())?;
    Ok(u64::try_from(ratio)?)
}

fn abs_diff(a: Amount, b: Amount) -> Result<Amount> {
    if a >= b {
        Ok(a.checked_sub(b)?)
    } else {
        Ok(b.checked_sub(a)?)
    }
}

pub(super) fn bump(map: &mut BTreeMap<String, usize>, key: &str) {
    *map.entry(key.to_owned()).or_insert(0) += 1;
}
