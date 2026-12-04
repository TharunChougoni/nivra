//! One strategy's state in a replay pass. A pass walks the tape once and
//! advances every leg over the same decoded events, so a leg reads the shared
//! scanner and universe and writes only its own book, selection, depth ledger,
//! worker and counters. Nothing one leg does reaches a sibling.
use super::scan::{RANKED, Scanned};
use super::{Parameters, TranslationParity, arithmetic, local, median};
use crate::runtime::Result;
use crate::runtime::strategy::{
    ABI, ActionResult, Market, Observation, Prospect, Worker, WorkerConfig, WorkerKey,
    parse_actions,
    selection::{Screen, Selection},
};
use chrono::{NaiveDate, Timelike};
use nivra_core::{
    decision::{CurrentReceipt, Intent, ReceiptPolicy, SleeveDecision, SleeveMaster},
    decision::{ProtectionReceipt, apply_protection_receipt},
    execution::{ExecutionSettings, Instrument, Portfolio, Position, Quote, Scanner},
    finance::{Amount, CostStack},
    historical::EventKind,
    market::MAX_FINANCIAL_AGE_MS,
    replay::digest,
    sleeve::{SizingPolicy, Sleeve, SleevePolicies},
    strategy::Feature,
    time::Timestamp,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// The manifest-derived values every leg of a pass shares.
pub(super) struct Shared<'a> {
    pub worker_config: &'a WorkerConfig,
    pub manifest: &'a [u8],
    /// The tape manifest's capital and costs, when it carries them; a leg's
    /// parameters override them.
    pub capital: Option<Amount>,
    pub costs: Option<CostStack>,
    /// The phase boundaries the recording controller traded under.
    pub execution: ExecutionSettings,
    /// The pinned research environment's hash; the same for every leg.
    pub env_sha256: Option<String>,
    pub first_at_ms: i64,
}

#[derive(Serialize)]
struct Trade {
    key: String,
    exit_at_ms: i64,
    units: u64,
    entry_price: nivra_core::finance::Price,
    exit_price: nivra_core::finance::Price,
    /// `strategy` for a strategy sell, else the held exit that fired.
    exit_reason: &'static str,
    net_pnl: Amount,
}

#[derive(Serialize)]
struct Refusal {
    at_ms: i64,
    index: usize,
    key: Option<String>,
    side: Option<&'static str>,
    reason: String,
}

#[derive(Serialize)]
struct CallFailure {
    at_ms: i64,
    reason: &'static str,
}

#[derive(Default, Serialize)]
struct Coverage {
    prospects: u64,
    fresh_quote: u64,
    calls_with_prospects: u64,
    calls_with_fresh_quote: u64,
    feature_rows: BTreeMap<Feature, u64>,
}

impl Coverage {
    fn observe(&mut self, prospects: &[Prospect], quotes: &BTreeMap<String, Quote>) {
        self.prospects += prospects.len() as u64;
        self.calls_with_prospects += u64::from(!prospects.is_empty());
        let mut quoted = 0;
        for prospect in prospects {
            quoted += u64::from(
                quotes
                    .get(&prospect.key)
                    .is_some_and(|quote| quote.bid_units > 0 && quote.ask_units > 0),
            );
            for feature in prospect.features.keys() {
                *self.feature_rows.entry(*feature).or_default() += 1;
            }
        }
        self.fresh_quote += quoted;
        self.calls_with_fresh_quote += u64::from(quoted > 0);
    }
}

const MAX_LISTED: usize = 2_000;

/// One call whose reply the pass has not read yet. The tape's receipts between
/// the observation and the gate arrive while the strategy works.
struct Pending {
    /// The event the call was made on: the worker's reply and the parity
    /// probe both read it.
    at: i64,
    gate_at: i64,
    /// The keys the call's actions may name.
    instruments: Vec<Instrument>,
    /// The quotes the call observed, before any late receipt replaced one.
    exec: BTreeMap<String, Quote>,
    /// The book the call was made on, for each sell fill's entry price.
    held: BTreeMap<String, Position>,
    prospects: Vec<Prospect>,
    seq: std::result::Result<u64, &'static str>,
}

/// What one leg's step reported to the pass.
pub(super) enum Step {
    /// The leg handled the event; the pass continues.
    Advanced,
    /// The caller stopped the replay: the pass ends with no report.
    Stop(&'static str),
}

/// One strategy replaying the shared tape on its own book and worker.
pub(super) struct Leg<'a> {
    source_sha256: String,
    parameters: Parameters,
    parity: Option<&'a mut TranslationParity>,
    screen: Option<Screen>,
    worker: Worker,
    capital: Amount,
    costs: CostStack,
    sizing: SizingPolicy,
    pub(super) portfolio: Portfolio,
    selection: Selection,
    /// Remaining depth of the latest original receipt per key.
    depth: BTreeMap<String, Quote>,
    dates: BTreeSet<NaiveDate>,
    coverage: Coverage,
    depth_events: usize,
    calls: usize,
    last_call_at: Option<i64>,
    trades: Vec<Trade>,
    refusals: Vec<Refusal>,
    outcomes: BTreeMap<String, usize>,
    actions: Vec<(i64, ActionResult)>,
    failures: BTreeMap<&'static str, usize>,
    first_failures: Vec<CallFailure>,
    high_water: Amount,
    worst_drawdown: Amount,
    event_count: usize,
    last_at_ms: i64,
    /// Whether this event's equity update runs: a step that saw neither a new
    /// depth receipt nor a receipt for a holding leaves the book as it was.
    settle_equity: bool,
    pending: Option<Pending>,
    /// Why this leg stopped producing a report; a dead leg is not advanced.
    dead: Option<String>,
}

/// The checks a candidate passes before the pass reads any tape: its own
/// parameters, source and safety. A refusal here belongs to this candidate
/// alone, and the pass still runs its siblings.
pub(super) fn preflight(
    source: &[u8],
    parameters: &Parameters,
    worker_config: &WorkerConfig,
) -> std::result::Result<Option<Screen>, String> {
    parameters.validate().map_err(str::to_owned)?;
    let screen = Screen::parse(&parameters.params).map_err(str::to_owned)?;
    if source.is_empty() || source.len() > 262_144 {
        return Err("strategy_replay_input_limit".into());
    }
    if let Err(reasons) = crate::runtime::strategy_library::review::static_check(
        &worker_config.python_path,
        source,
        worker_config.env_dir.is_some(),
    ) {
        return Err(format!("strategy_review_unsafe: {}", reasons.join(",")));
    }
    Ok(screen)
}

impl<'a> Leg<'a> {
    /// Start one candidate's worker and book. The candidate already passed
    /// [`preflight`].
    pub(super) fn start(
        source: &[u8],
        parameters: Parameters,
        screen: Option<Screen>,
        parity: Option<&'a mut TranslationParity>,
        shared: &Shared<'_>,
    ) -> Result<Self> {
        let capital = parameters
            .capital
            .or(shared.capital)
            .ok_or("strategy_replay_capital_required")?;
        let costs = parameters
            .costs
            .clone()
            .or_else(|| shared.costs.clone())
            .ok_or("strategy_replay_costs_required")?;
        costs
            .validate()
            .map_err(|_| "strategy_replay_costs_required")?;
        let source_sha256 = digest(source);
        let params_bytes = serde_json::to_vec(&parameters.params)
            .map_err(|_| "strategy_replay_parameters_invalid")?;
        let replay_worker_cfg = WorkerConfig {
            backoff_base_ms: 0,
            quarantine_failures: 0,
            ..shared.worker_config.clone()
        };
        let worker = Worker::start(
            WorkerKey {
                source_sha256: source_sha256.clone(),
                params_sha256: digest(&params_bytes),
            },
            source.to_vec(),
            parameters.params.clone(),
            replay_worker_cfg,
            shared.first_at_ms,
            None,
        )?;
        let mut portfolio = Portfolio::with_capital(capital);
        portfolio.costs = Some(costs.clone());
        let sizing = parameters
            .sizing
            .clone()
            .unwrap_or_else(SizingPolicy::shipped_cash);
        portfolio.sizing = Some(SleevePolicies::funded(&portfolio, |sleeve| {
            (sleeve == Sleeve::Cash).then(|| sizing.clone())
        })?);
        portfolio.model_led = true;
        portfolio.settings = shared.execution.clone();
        // The parameters set which exits execute, whatever the tape recorded.
        portfolio.settings.exit_policy = parameters.exit_policy.clone();
        if let Some(policy) = &parameters.risk_policy {
            portfolio.attach_risk(
                policy.clone(),
                Timestamp::from_epoch_millis(shared.first_at_ms)?.ist_date(),
            )?;
        }
        Ok(Self {
            source_sha256,
            parameters,
            parity,
            screen,
            worker,
            capital,
            costs,
            sizing,
            portfolio,
            selection: Selection::default(),
            depth: BTreeMap::new(),
            dates: BTreeSet::new(),
            coverage: Coverage::default(),
            depth_events: 0,
            calls: 0,
            last_call_at: None,
            trades: Vec::new(),
            refusals: Vec::new(),
            outcomes: BTreeMap::new(),
            actions: Vec::new(),
            failures: BTreeMap::new(),
            first_failures: Vec::new(),
            high_water: capital,
            worst_drawdown: Amount::ZERO,
            event_count: 0,
            last_at_ms: shared.first_at_ms,
            settle_equity: false,
            pending: None,
            dead: None,
        })
    }

    pub(super) fn is_dead(&self) -> bool {
        self.dead.is_some()
    }

    pub(super) fn kill(&mut self, reason: String) {
        self.dead = Some(reason);
    }

    /// The failure code that stopped this leg, if one did.
    pub(super) fn death(&self) -> Option<&str> {
        self.dead.as_deref()
    }

    /// How many strategy calls this leg has made.
    pub(super) fn calls(&self) -> usize {
        self.calls
    }

    /// The tape position of this leg's last call.
    pub(super) fn last_call_at(&self) -> Option<i64> {
        self.last_call_at
    }

    /// Advance this leg by one scanned tape event: depth, held protection, the
    /// selection and the worker. A pending call sees the book after receipts
    /// through its gate, including any fills from held protection.
    pub(super) fn advance(
        &mut self,
        scanned: &Scanned,
        scanner: &Scanner,
        universe: &BTreeMap<String, Instrument>,
        stop: &dyn Fn() -> Option<&'static str>,
    ) -> Result<Step> {
        let Scanned {
            event,
            day,
            new_session,
            ranked,
        } = scanned;
        let now = event.at;
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.gate_at < now)
        {
            self.settle()?;
        }
        self.last_at_ms = now;
        self.event_count += 1;
        self.settle_equity = false;
        if *new_session {
            self.portfolio.closed = false;
            self.selection.clear();
            self.depth.clear();
        }
        let time = local(now)?;
        let minute = time.hour() * 60 + time.minute();
        if minute >= self.portfolio.settings.session_end_minute {
            nivra_core::decision::close_portfolio(&mut self.portfolio);
            return Ok(Step::Advanced);
        }
        let screening = matches!(event.kind, EventKind::Screen);
        // Only an archived full quote is executable. A legacy screening row
        // updates the scanner and never prices a fill.
        let executable =
            |o: &nivra_core::historical::Observation| !screening || o.archive_sha256.is_some();
        let mut changed = BTreeSet::new();
        for o in &event.observations {
            let newer = executable(o)
                && match self.depth.get_mut(&o.key) {
                    Some(old) => {
                        // One ordering rule for live samples and replayed depth.
                        let replaces = o.quote.clock().replaces(old.clock());
                        if replaces {
                            old.clone_from(&o.quote);
                        }
                        replaces
                    }
                    None => {
                        self.depth.insert(o.key.clone(), o.quote.clone());
                        true
                    }
                };
            if newer && o.quote.fresh(now, MAX_FINANCIAL_AGE_MS) {
                changed.insert(o.key.as_str());
            }
        }
        let held_keys: BTreeSet<_> = self.portfolio.positions.keys().cloned().collect();
        if let Some(ranked) = ranked {
            self.selection.refresh(
                scanner,
                now,
                self.screen.as_ref(),
                &held_keys,
                ranked.iter().map(|prospect| prospect.key.as_str()),
                RANKED,
            );
        }
        // This receipt's own executable quotes for the book's holdings. The
        // paper controller protects the keys its receipt committed, so a scan
        // receipt for another name never prices a held exit from an older
        // quote.
        let receipt: BTreeMap<_, _> = changed
            .iter()
            .filter(|key| held_keys.contains(**key))
            .map(|&key| (key.to_owned(), self.depth[key].clone()))
            .collect();
        if changed.is_empty() {
            return Ok(Step::Advanced);
        }
        self.settle_equity = true;
        self.depth_events += usize::from(!changed.is_empty());
        // Held exits, exactly as the paper controller's quote commit runs
        // them: the receipt's quotes, in receipt order, with the same latched
        // trigger and the same depth the receipt displayed.
        if !receipt.is_empty() {
            let held = self.portfolio.positions.clone();
            let outcome = apply_protection_receipt(
                &mut self.portfolio,
                ProtectionReceipt {
                    session: *day,
                    at_ms: now,
                    expiry_cutoff_minute: None,
                },
                receipt,
            )?;
            for fill in &self.portfolio.fills[outcome.fills] {
                let position = held
                    .get(&fill.instrument.key)
                    .ok_or("strategy_replay_trade_mismatch")?;
                self.trades.push(Trade {
                    key: fill.instrument.key.clone(),
                    exit_at_ms: now,
                    units: fill.units,
                    entry_price: position.entry,
                    exit_price: fill.price,
                    exit_reason: fill.exit_reason.expect("protective fill reason").as_str(),
                    net_pnl: Amount::ZERO,
                });
            }
            self.depth.extend(outcome.remaining_quotes);
        }
        let in_session = (self.portfolio.settings.session_start_minute
            ..self.portfolio.settings.session_end_minute)
            .contains(&minute);
        let in_window = self.parameters.from_ms.is_none_or(|from| now >= from)
            && self.parameters.to_ms.is_none_or(|to| now <= to);
        let prospects = self
            .selection
            .prospects(scanner, now, self.parameters.top_n, |key| {
                !self.portfolio.positions.contains_key(key)
                    && self.depth.get(key).is_some_and(|quote| {
                        quote.fresh(now, MAX_FINANCIAL_AGE_MS)
                            && quote.bid_units > 0
                            && quote.ask_units > 0
                    })
            });
        let relevant = held_keys.iter().any(|key| changed.contains(key.as_str()))
            || prospects
                .iter()
                .any(|prospect| changed.contains(prospect.key.as_str()));
        if self.pending.is_some() || !(in_session && in_window && relevant) {
            self.drawdown()?;
            return Ok(Step::Advanced);
        }
        // What a call sees: every held key's newest sample, then the
        // prospects'. The paper controller freezes the same two groups.
        let mut fresh: BTreeMap<String, Quote> = self
            .portfolio
            .positions
            .keys()
            .filter_map(|key| {
                self.depth
                    .get(key)
                    .filter(|quote| quote.fresh(now, MAX_FINANCIAL_AGE_MS))
                    .map(|quote| (key.clone(), quote.clone()))
            })
            .collect();
        fresh.extend(
            prospects
                .iter()
                .map(|prospect| (prospect.key.clone(), self.depth[&prospect.key].clone())),
        );
        if let Some(reason) = stop() {
            return Ok(Step::Stop(reason));
        }
        self.dates.insert(*day);
        self.calls += 1;
        self.last_call_at = Some(now);
        let observation = Observation::new(
            now,
            &self.parameters.params,
            Market::Cash(&prospects),
            &fresh,
            &self.portfolio,
            universe,
            &self.costs,
        )?;
        self.coverage.observe(&prospects, &fresh);
        let seq = serde_json::to_vec(&observation)
            .map_err(|_| "strategy_input_limit")
            .and_then(|input| self.worker.send(&input, now));
        let instruments: Vec<Instrument> = observation.instruments().cloned().collect();
        let gate_at = now.saturating_add(self.parameters.decision_latency_ms.unwrap_or(0));
        self.pending = Some(Pending {
            at: now,
            gate_at,
            instruments,
            held: self.portfolio.positions.clone(),
            exec: fresh,
            prospects,
            seq,
        });
        if gate_at == now {
            self.settle()?;
        } else {
            self.drawdown()?;
        }
        Ok(Step::Advanced)
    }

    pub(super) fn settle(&mut self) -> Result<()> {
        let Some(Pending {
            at,
            gate_at,
            instruments,
            exec,
            held,
            prospects,
            seq,
        }) = self.pending.take()
        else {
            return Ok(());
        };
        let called = seq
            .and_then(|seq| self.worker.reply(seq, at))
            .and_then(|bytes| parse_actions(&bytes, &instruments));
        let time = local(gate_at)?;
        if time.hour() * 60 + time.minute() >= self.portfolio.settings.session_end_minute {
            nivra_core::decision::close_portfolio(&mut self.portfolio);
            return Ok(());
        }
        if let Some(parity) = self.parity.as_deref_mut() {
            parity.observe(at, &prospects, called.as_deref().ok());
        }
        match called {
            Err(reason) => {
                *self.failures.entry(reason).or_default() += 1;
                if self.first_failures.len() < 20 {
                    self.first_failures.push(CallFailure { at_ms: at, reason });
                }
            }
            Ok(actions) => {
                let master = SleeveMaster::at(Sleeve::Cash, at, &instruments)?;
                let outcome = SleeveDecision {
                    book: std::mem::take(&mut self.portfolio),
                    master,
                    observed_quotes: exec,
                    intents: actions.into_iter().map(Intent::from).collect(),
                    run: &self.source_sha256,
                    buy_gate: None,
                    decision_at_ms: gate_at,
                    receipt_policy: ReceiptPolicy::replay(),
                }
                .evaluate(
                    |key| {
                        self.depth.get(key).map(|quote| CurrentReceipt {
                            quote,
                            available_at_ms: quote.receipt,
                        })
                    },
                    &|| gate_at,
                )?;
                for fill in outcome.fills().iter().filter(|f| !f.buy) {
                    self.trades.push(Trade {
                        key: fill.instrument.key.clone(),
                        exit_at_ms: gate_at,
                        units: fill.units,
                        // A sell passes the planner check only on a key held
                        // before the call.
                        entry_price: held
                            .get(&fill.instrument.key)
                            .ok_or("strategy_replay_trade_mismatch")?
                            .entry,
                        exit_price: fill.price,
                        exit_reason: "strategy",
                        net_pnl: Amount::ZERO,
                    });
                }
                for (key, quote) in &outcome.quotes {
                    if let Some(target) = self.depth.get_mut(key) {
                        nivra_core::decision::sync_remaining_depth(target, quote);
                    } else {
                        self.depth.insert(key.clone(), quote.clone());
                    }
                }
                self.portfolio = outcome.book;
                self.settle_equity = true;
                self.record_actions(at, gate_at, outcome.actions);
            }
        }
        self.drawdown()
    }

    fn record_actions(&mut self, observed_at: i64, gate_at: i64, actions: Vec<ActionResult>) {
        for action in actions {
            *self.outcomes.entry(action.outcome.clone()).or_default() += 1;
            if action.outcome != "filled" && action.outcome != "exit_revised" {
                self.refusals.push(Refusal {
                    at_ms: gate_at,
                    index: action.index,
                    key: action.key.clone(),
                    side: action.side,
                    reason: action.outcome.clone(),
                });
            }
            if self.actions.len() < MAX_LISTED {
                self.actions.push((observed_at, action));
            }
        }
    }

    /// Track the running drawdown after the event's book changes.
    fn drawdown(&mut self) -> Result<()> {
        if !self.settle_equity {
            return Ok(());
        }
        let equity = self.portfolio.equity()?;
        self.high_water = self.high_water.max(equity);
        self.worst_drawdown = self
            .worst_drawdown
            .max(self.high_water.checked_sub(equity)?);
        Ok(())
    }

    /// The leg's canonical report for the pass. `events_sha256` is the digest
    /// the shared reader computed over the one decoded event stream.
    pub(super) fn report(mut self, shared: &Shared<'_>, events_sha256: String) -> Result<Value> {
        self.portfolio
            .reconcile()
            .map_err(|_| "strategy_replay_reconciliation_failed")?;
        // FIFO net realised P&L per sell fill, after both legs' fees, in fill
        // order.
        let realised: Vec<Amount> = self
            .portfolio
            .fills
            .iter()
            .zip(self.portfolio.realised_net_pnl())
            .filter(|(fill, _)| !fill.buy)
            .map(|(_, pnl)| pnl.ok_or("strategy_replay_pnl_unavailable"))
            .collect::<std::result::Result<_, _>>()?;
        if realised.len() != self.trades.len() {
            return Err("strategy_replay_trade_mismatch".into());
        }
        for (trade, pnl) in self.trades.iter_mut().zip(&realised) {
            trade.net_pnl = *pnl;
        }
        let mut net_pnl = Amount::ZERO;
        let mut wins = 0u64;
        for pnl in &realised {
            net_pnl = net_pnl.checked_add(*pnl)?;
            wins += u64::from(*pnl > Amount::ZERO);
        }
        let (mut fees, mut turnover) = (Amount::ZERO, Amount::ZERO);
        for fill in &self.portfolio.fills {
            fees = fees.checked_add(fill.fee)?;
            turnover = turnover.checked_add(
                fill.price
                    .amount()
                    .checked_mul(Amount::from_unsigned(fill.units))?,
            )?;
        }
        let win_rate = if realised.is_empty() {
            None
        } else {
            Some(arithmetic(
                Amount::from_unsigned(wins)
                    .checked_div(Amount::from_unsigned(realised.len() as u64)),
            )?)
        };
        let as_of = self.last_at_ms;
        let unmarked: Vec<&String> = self
            .portfolio
            .positions
            .iter()
            .filter(|(key, _)| {
                !self
                    .depth
                    .get(*key)
                    .is_some_and(|q| q.fresh(as_of, MAX_FINANCIAL_AGE_MS))
            })
            .map(|(key, _)| key)
            .collect();
        let truncated = self.refusals.len().saturating_sub(MAX_LISTED);
        self.refusals.truncate(MAX_LISTED);
        Ok(json!({
            "abi": ABI,
            "report_version": 1,
            "paper_only": true,
            "source_sha256": self.source_sha256,
            "parameters": self.parameters,
            "manifest_sha256": digest(shared.manifest),
            "events_sha256": events_sha256,
            "engine_sha256": nivra_core::replay::engine_fingerprint(),
            "adapter_sha256": super::adapter_sha256(),
            "worker": {
                "call_deadline_ms": shared.worker_config.call_deadline_ms,
                "memory_mb": shared.worker_config.memory_mb,
                "max_output_bytes": shared.worker_config.max_output_bytes,
                "env_sha256": shared.env_sha256,
                "runner_sha256": super::super::runner_sha256(),
            },
            "capital": self.capital,
            "sizing": self.sizing,
            "costs": self.costs,
            "tape": {
                "dates": self.dates,
                "first_at_ms": Some(shared.first_at_ms),
                "last_at_ms": as_of,
                "events": self.event_count,
                "depth_events": self.depth_events,
                "strategy_calls": self.calls,
                "observation_coverage": self.coverage,
            },
            "summary": {
                "trades": realised.len(),
                "wins": wins,
                "win_rate": win_rate,
                "net_pnl": net_pnl,
                "median_trade": median(realised)?,
                "worst_drawdown": self.worst_drawdown,
                "fees": fees,
                "turnover": turnover,
                "ending_cash": self.portfolio.cash,
                "marked_equity": if unmarked.is_empty() { Some(self.portfolio.equity()?) } else { None },
                "open_positions": self.portfolio.positions.len(),
                "book_closed": self.portfolio.closed,
                "unmarked_positions": unmarked,
            },
            "trades": self.trades,
            "fills": self.portfolio.fills,
            "open_positions": self.portfolio.positions,
            "action_outcomes": self.outcomes,
            "action_trace": self.actions,
            "action_trace_truncated": self.outcomes.values().sum::<usize>() - self.actions.len(),
            "refusals": self.refusals,
            "refusals_truncated": truncated,
            "strategy_failures": self.failures,
            "first_strategy_failures": self.first_failures,
        }))
    }
}
