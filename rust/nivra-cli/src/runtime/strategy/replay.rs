//! After-cost replay of a `strategy_actions_v1` strategy over a recorded quote
//! tape. Selected depth receipts drive calls after held protection. The same
//! selection and executable freshness rules apply to paper calls. Only
//! original receipts fill; nothing is interpolated or carried forward.
use super::{
    ABI, ActionResult, MAX_PROSPECTS, Observation, Worker, WorkerConfig, WorkerKey, apply,
    parse_output,
    selection::{REFRESH_MS, Screen, Selection},
};
use crate::runtime::Result;
use crate::runtime::strategy_library::review;
use chrono::{DateTime, FixedOffset, NaiveDate, Timelike};
use nivra_core::{
    execution::{ExecutionSettings, ExitPolicy, Instrument, Portfolio, Quote, Scanner},
    finance::{Amount, CostStack},
    historical::{Event, EventKind},
    market::MAX_FINANCIAL_AGE_MS,
    replay::digest,
    sleeve::{SizingPolicy, SleevePolicies},
    strategy::Feature,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Replay options. `capital` and `costs` default to the tape manifest's.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Parameters {
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capital: Option<Amount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub costs: Option<CostStack>,
    /// The cash sleeve's sizing policy; absent uses the shipped cash policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sizing: Option<SizingPolicy>,
    /// The planner config's `exit_policy`; absent executes every held stop,
    /// target and time exit, as a model-led paper book does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_policy: Option<ExitPolicy>,
    /// The strategy's own parameter object, passed as `params`.
    #[serde(default = "empty_object")]
    pub params: Value,
    #[serde(default = "default_top_n")]
    pub top_n: usize,
    /// How long after it froze an observation a strategy's actions execute.
    /// The paper controller applies them only while each key's executable
    /// quote is still the one it observed, so a receipt that replaces a quote
    /// inside this window makes that action `quote_unavailable`. Absent keeps
    /// the historical model: the actions apply on the observed receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_latency_ms: Option<i64>,
    /// Inclusive window for strategy calls. Held exits run on every receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_ms: Option<i64>,
}
fn empty_object() -> Value {
    json!({})
}
fn default_top_n() -> usize {
    20
}
/// The longest modelled decision latency. One minute covers a sandboxed call
/// and keeps the tape lookahead bounded.
const MAX_DECISION_LATENCY_MS: i64 = 60_000;
/// Tape events the replay scans while one strategy call runs. That is the
/// lookahead the modelled latency needs, bounded so a dense tape cannot stall
/// a call.
const DECISION_AHEAD: usize = 4_096;
impl Parameters {
    pub(crate) fn validate(&self) -> std::result::Result<(), &'static str> {
        if self.version != 1
            || !self.params.is_object()
            || !(1..=MAX_PROSPECTS).contains(&self.top_n)
            || self
                .decision_latency_ms
                .is_some_and(|latency| !(0..=MAX_DECISION_LATENCY_MS).contains(&latency))
            || self.capital.is_some_and(|c| c <= Amount::ZERO)
            || self.costs.as_ref().is_some_and(|c| c.validate().is_err())
            || self.sizing.as_ref().is_some_and(|s| s.validate().is_err())
            || self
                .exit_policy
                .as_ref()
                .is_some_and(|p| p.validate().is_err())
            || self.from_ms.zip(self.to_ms).is_some_and(|(f, t)| f > t)
        {
            return Err("strategy_replay_parameters_invalid");
        }
        Ok(())
    }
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
    fn observe(&mut self, prospects: &[super::Prospect], quotes: &BTreeMap<String, Quote>) {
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

fn local(at: i64) -> std::result::Result<DateTime<FixedOffset>, &'static str> {
    Ok(DateTime::from_timestamp_millis(at)
        .ok_or("strategy_replay_clock_invalid")?
        .with_timezone(&FixedOffset::east_opt(19_800).ok_or("strategy_replay_clock_invalid")?))
}

fn arithmetic<T, E>(value: std::result::Result<T, E>) -> std::result::Result<T, &'static str> {
    value.map_err(|_| "strategy_replay_arithmetic_failed")
}

fn median(mut values: Vec<Amount>) -> std::result::Result<Option<Amount>, &'static str> {
    if values.is_empty() {
        return Ok(None);
    }
    values.sort();
    let mid = values.len() / 2;
    Ok(Some(if values.len() % 2 == 1 {
        values[mid]
    } else {
        arithmetic(
            arithmetic(values[mid - 1].checked_add(values[mid]))?
                .checked_div(Amount::from_integer(2)),
        )?
    }))
}

/// The hash of the code that turns strategy actions into fills: this file, the
/// contract beside it, and the Python worker runner. The paper controller runs
/// an entry only when its report names this build's hash.
pub(crate) fn adapter_sha256() -> String {
    digest(
        [
            include_str!("mod.rs"),
            include_str!("replay.rs"),
            include_str!("replay/prefetch.rs"),
            include_str!("replay/scan.rs"),
            include_str!("../../../../nivra-core/src/historical/event_encoding.rs"),
            include_str!("../paper_replay/archive_window.rs"),
            include_str!("selection.rs"),
            include_str!("../../../../nivra-core/src/strategy.rs"),
            include_str!("../../../../nivra-core/src/sleeve.rs"),
            include_str!("../planner/plan.rs"),
            include_str!("runner.py"),
        ]
        .concat()
        .as_bytes(),
    )
}

/// A replay that `stop` ended before the tape did. It has no report.
#[derive(Debug)]
pub(crate) struct Stopped {
    pub reason: &'static str,
    pub strategy_calls: usize,
    pub last_at_ms: Option<i64>,
}

mod prefetch;
mod scan;
mod translation;
use prefetch::Prefetch;
use scan::{Scan, Scanned};
pub(crate) use translation::TranslationParity;

/// Journal bytes are verified and decoded at the input boundary. The archive
/// supplies the same event type directly.
pub(crate) struct EventSource<'a> {
    events: Box<dyn Iterator<Item = Result<Event>> + Send + 'a>,
    journal_sha256: Option<String>,
}

impl<'a> EventSource<'a> {
    pub(crate) fn journal(bytes: &'a [u8]) -> Self {
        let events = bytes
            .split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| nivra_cli::strategy_actions::parse_event_line(line).map_err(Into::into));
        Self {
            events: Box::new(events),
            journal_sha256: Some(digest(bytes)),
        }
    }

    pub(crate) fn archive(events: impl Iterator<Item = Result<Event>> + Send + 'a) -> Self {
        Self {
            events: Box::new(events),
            journal_sha256: None,
        }
    }
}

pub(crate) fn run(
    worker_config: &WorkerConfig,
    source: &[u8],
    parameters: &Parameters,
    manifest: &[u8],
    events: EventSource<'_>,
    stop: &dyn Fn() -> Option<&'static str>,
) -> Result<std::result::Result<Value, Stopped>> {
    run_with_parity(
        worker_config,
        source,
        parameters,
        manifest,
        events,
        stop,
        None,
    )
}

/// Replay `source` over the tape on a persistent strategy worker. The report is
/// deterministic for the same source, parameters, tape, engine and worker limits,
/// holds no floats, and is hashed with the canonical artifact encoding. `stop`
/// is asked before each strategy call; a reason ends the replay with no report.
pub(crate) fn run_with_parity(
    worker_config: &WorkerConfig,
    source: &[u8],
    parameters: &Parameters,
    manifest: &[u8],
    events: EventSource<'_>,
    stop: &dyn Fn() -> Option<&'static str>,
    parity: Option<&mut TranslationParity>,
) -> Result<std::result::Result<Value, Stopped>> {
    parameters.validate()?;
    let screen = Screen::parse(&parameters.params)?;
    if source.is_empty() || source.len() > 262_144 || manifest.len() > 512 * 1024 {
        return Err("strategy_replay_input_limit".into());
    }
    if let Err(reasons) = review::static_check(
        &worker_config.python_path,
        source,
        worker_config.env_dir.is_some(),
    ) {
        return Err(format!("strategy_review_unsafe: {}", reasons.join(",")).into());
    }
    let identity = nivra_cli::strategy_archive::manifest_identity(manifest)?;
    let universe: BTreeMap<String, Instrument> = identity
        .universe
        .into_iter()
        .map(|i| (i.key.clone(), i))
        .collect();
    if identity.events_sha256.is_some() && identity.events_sha256 != events.journal_sha256 {
        return Err("strategy_archive_binding_mismatch".into());
    }
    let check = nivra_cli::strategy_actions::EventCheck::new(
        identity.first_day,
        identity.last_day,
        &universe,
    );
    std::thread::scope(|scope| {
        let inputs = Inputs {
            worker_config,
            source,
            parameters,
            manifest,
            stop,
            screen,
            universe: &universe,
        };
        replay(inputs, Prefetch::spawn(scope, events.events, check), parity)
    })
}

/// The validated inputs of one replay.
struct Inputs<'a> {
    worker_config: &'a WorkerConfig,
    source: &'a [u8],
    parameters: &'a Parameters,
    manifest: &'a [u8],
    stop: &'a dyn Fn() -> Option<&'static str>,
    screen: Option<Screen>,
    universe: &'a BTreeMap<String, Instrument>,
}

fn replay(
    inputs: Inputs<'_>,
    mut prefetch: Prefetch<'_>,
    mut parity: Option<&mut TranslationParity>,
) -> Result<std::result::Result<Value, Stopped>> {
    let Inputs {
        worker_config,
        source,
        parameters,
        manifest,
        stop,
        screen,
        universe,
    } = inputs;
    let mut tape = prefetch.by_ref().peekable();
    let first_at_ms = match tape.peek() {
        Some(Ok(event)) => event.at,
        Some(Err(_)) => return Err(tape.next().expect("peeked").expect_err("peeked error")),
        None => return Err("action_replay_empty_tape".into()),
    };
    let manifest_value: Value =
        serde_json::from_slice(manifest).map_err(|_| "strategy_replay_manifest_invalid")?;
    let capital = match parameters.capital {
        Some(capital) => capital,
        None => serde_json::from_value(manifest_value["capital"].clone())
            .map_err(|_| "strategy_replay_capital_required")?,
    };
    let costs: CostStack = match &parameters.costs {
        Some(costs) => costs.clone(),
        None => serde_json::from_value(manifest_value["paper_costs"].clone())
            .map_err(|_| "strategy_replay_costs_required")?,
    };
    costs
        .validate()
        .map_err(|_| "strategy_replay_costs_required")?;
    // The phase boundaries the recording controller traded under. A tape
    // written before the field existed keeps the compiled defaults.
    let execution: ExecutionSettings = match manifest_value.get("execution") {
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|_| "strategy_replay_execution_invalid")?,
        None => ExecutionSettings::default(),
    };
    execution
        .validate()
        .map_err(|_| "strategy_replay_execution_invalid")?;
    let env_sha256 = worker_config
        .env_sha256()
        .map_err(|_| "strategy_replay_env_invalid")?;
    let source_sha256 = digest(source);
    let params_bytes =
        serde_json::to_vec(&parameters.params).map_err(|_| "strategy_replay_parameters_invalid")?;
    let replay_worker_cfg = WorkerConfig {
        backoff_base_ms: 0,
        quarantine_failures: 0,
        ..worker_config.clone()
    };
    let mut worker = Worker::start(
        WorkerKey {
            source_sha256: source_sha256.clone(),
            params_sha256: digest(&params_bytes),
        },
        source.to_vec(),
        parameters.params.clone(),
        replay_worker_cfg,
        first_at_ms,
        None,
    )?;
    let mut portfolio = Portfolio::with_capital(capital);
    portfolio.costs = Some(costs.clone());
    let sizing = parameters
        .sizing
        .clone()
        .unwrap_or_else(SizingPolicy::shipped_cash);
    // A cash replay has no options sleeve; its policy is never read.
    portfolio.sizing = Some(SleevePolicies {
        cash: sizing.clone(),
        options: sizing.clone(),
    });
    portfolio.model_led = true;
    portfolio.settings = execution;
    // The parameters decide which exits execute, whatever the tape recorded.
    portfolio.settings.exit_policy = parameters.exit_policy.clone();
    let mut scanner = Scanner::default();
    nivra_cli::strategy_archive::load_daily_volume_baselines(&mut scanner, manifest)?;
    let mut scan = Scan::new(scanner, universe);
    let mut coverage = Coverage::default();
    let mut selection = Selection::default();
    // Remaining depth of the latest original receipt per key.
    let mut depth = BTreeMap::<String, Quote>::new();
    let mut dates = BTreeSet::<NaiveDate>::new();
    let (mut depth_events, mut calls) = (0usize, 0usize);
    let mut last_call_at = None::<i64>;
    let mut trades = Vec::<Trade>::new();
    let mut refusals = Vec::<Refusal>::new();
    let mut outcomes = BTreeMap::<String, usize>::new();
    let mut failures = BTreeMap::<&'static str, usize>::new();
    let mut first_failures = Vec::<CallFailure>::new();
    let mut high_water = capital;
    let mut worst_drawdown = Amount::ZERO;
    let (mut last_at_ms, mut event_count) = (first_at_ms, 0usize);
    // Events the scan has already taken from the tape while a strategy worked.
    let mut ahead = VecDeque::<Result<Scanned>>::new();
    while let Some(scanned) = ahead.pop_front().or_else(|| scan.next(&mut tape)) {
        let Scanned {
            event,
            day,
            new_session,
            ranked,
        } = scanned?;
        let event = &event;
        let now = event.at;
        last_at_ms = now;
        event_count += 1;
        if let Some(reason) = stop() {
            return Ok(Err(Stopped {
                reason,
                strategy_calls: calls,
                last_at_ms: last_call_at,
            }));
        }
        if new_session {
            selection.clear();
            depth.clear();
        }
        let screening = matches!(event.kind, EventKind::Screen);
        // Only an archived full quote is executable. A legacy screening row
        // updates the scanner and never prices a fill.
        let executable =
            |o: &nivra_core::historical::Observation| !screening || o.archive_sha256.is_some();
        let mut changed = BTreeSet::new();
        for o in &event.observations {
            let newer = executable(o)
                && match depth.get_mut(&o.key) {
                    Some(old) => {
                        // One ordering rule for live samples and replayed depth.
                        let replaces = o.quote.clock().replaces(old.clock());
                        if replaces {
                            old.clone_from(&o.quote);
                        }
                        replaces
                    }
                    None => {
                        depth.insert(o.key.clone(), o.quote.clone());
                        true
                    }
                };
            if newer && o.quote.fresh(now, MAX_FINANCIAL_AGE_MS) {
                changed.insert(o.key.as_str());
            }
        }
        let held_keys: BTreeSet<_> = portfolio.positions.keys().cloned().collect();
        if let Some(ranked) = &ranked {
            selection.refresh(
                &scan.scanner,
                now,
                screen.as_ref(),
                &held_keys,
                ranked.iter().map(|prospect| prospect.key.as_str()),
                scan::RANKED,
            );
        }
        // This receipt's own executable quotes for the book's holdings. The
        // paper controller protects the keys its receipt committed, so a scan
        // receipt for another name never prices a held exit from an older
        // quote.
        let mut receipt: BTreeMap<String, Quote> = event
            .observations
            .iter()
            .filter(|o| held_keys.contains(&o.key))
            .filter(|o| executable(o) && o.quote.fresh(now, MAX_FINANCIAL_AGE_MS))
            .map(|o| (o.key.clone(), o.quote.clone()))
            .collect();
        if changed.is_empty() && receipt.is_empty() {
            continue;
        }
        depth_events += usize::from(!changed.is_empty());
        // Held exits, exactly as the paper controller's quote commit runs
        // them: the receipt's quotes, in receipt order, with the same latched
        // trigger and the same depth the receipt displayed.
        if !receipt.is_empty() {
            let held = portfolio.positions.clone();
            let before = portfolio.fills.len();
            portfolio.apply_at(day, now, &receipt, &[])?;
            for fill in &portfolio.fills[before..] {
                let position = held
                    .get(&fill.instrument.key)
                    .ok_or("strategy_replay_trade_mismatch")?;
                trades.push(Trade {
                    key: fill.instrument.key.clone(),
                    exit_at_ms: now,
                    units: fill.units,
                    entry_price: position.entry,
                    exit_price: fill.price,
                    exit_reason: fill.exit_reason.expect("protective fill reason").as_str(),
                    net_pnl: Amount::ZERO,
                });
            }
            for fill in &portfolio.fills[before..] {
                let quote = receipt
                    .get_mut(&fill.instrument.key)
                    .ok_or("strategy_replay_trade_mismatch")?;
                quote.consume(fill);
                // The sample keeps a newer receipt's depth: only the receipt
                // this fill priced leaves the book short.
                if let Some(sample) = depth.get_mut(&fill.instrument.key)
                    && sample.clock() == quote.clock()
                {
                    sample.clone_from(quote);
                }
            }
        }
        let minute = local(now)?.hour() * 60 + local(now)?.minute();
        let in_session = (portfolio.settings.session_start_minute
            ..portfolio.settings.session_end_minute)
            .contains(&minute);
        let in_window = parameters.from_ms.is_none_or(|from| now >= from)
            && parameters.to_ms.is_none_or(|to| now <= to);
        let prospects = selection.prospects(&scan.scanner, now, parameters.top_n, |key| {
            !portfolio.positions.contains_key(key)
                && depth.get(key).is_some_and(|quote| {
                    quote.fresh(now, MAX_FINANCIAL_AGE_MS)
                        && quote.bid_units > 0
                        && quote.ask_units > 0
                })
        });
        let relevant = held_keys.iter().any(|key| changed.contains(key.as_str()))
            || prospects
                .iter()
                .any(|prospect| changed.contains(prospect.key.as_str()));
        if in_session && in_window && relevant {
            // What a call sees: every held key's newest sample, then the
            // prospects'. The paper controller freezes the same two groups.
            let mut fresh: BTreeMap<String, Quote> = portfolio
                .positions
                .keys()
                .filter_map(|key| {
                    depth
                        .get(key)
                        .filter(|quote| quote.fresh(now, MAX_FINANCIAL_AGE_MS))
                        .map(|quote| (key.clone(), quote.clone()))
                })
                .collect();
            fresh.extend(
                prospects
                    .iter()
                    .map(|prospect| (prospect.key.clone(), depth[&prospect.key].clone())),
            );
            if let Some(reason) = stop() {
                return Ok(Err(Stopped {
                    reason,
                    strategy_calls: calls,
                    last_at_ms: last_call_at,
                }));
            }
            dates.insert(day);
            calls += 1;
            last_call_at = Some(now);
            let observation = Observation::new(
                now,
                &parameters.params,
                &prospects,
                &fresh,
                &portfolio,
                universe,
                &costs,
            )?;
            coverage.observe(&prospects, &fresh);
            let sent = serde_json::to_vec(&observation)
                .map_err(|_| "strategy_input_limit")
                .and_then(|input| worker.send(&input, now));
            // The tape's receipts between this observation and the gate arrive
            // while the strategy works, as the controller scans them; they are
            // replayed in tape order after these actions.
            let gate_at = now.saturating_add(parameters.decision_latency_ms.unwrap_or(0));
            while ahead.len() < DECISION_AHEAD {
                let Some(next) = scan.next(&mut tape) else {
                    break;
                };
                let after = next
                    .as_ref()
                    .map_or(true, |scanned| scanned.event.at > gate_at);
                ahead.push_back(next);
                if after {
                    break;
                }
            }
            // An action applies only while its key's executable quote is still
            // the one observed. A receipt that replaced it makes the action
            // `quote_unavailable`, as the paper controller drops it, and a
            // quote aged past the bound at the gate is refused.
            let mut exec = fresh.clone();
            for late in &ahead {
                let Ok(late) = late else { continue };
                // Only a receipt the controller committed before the actions
                // apply can replace the quote they observed.
                if late.event.at > gate_at {
                    continue;
                }
                let screening = matches!(late.event.kind, EventKind::Screen);
                for o in &late.event.observations {
                    if (screening && o.archive_sha256.is_none())
                        || exec
                            .get(&o.key)
                            .is_none_or(|observed| !o.quote.clock().replaces(observed.clock()))
                    {
                        continue;
                    }
                    exec.remove(&o.key);
                }
            }
            exec.retain(|_, quote| quote.fresh(gate_at, MAX_FINANCIAL_AGE_MS));
            let called = sent
                .and_then(|seq| worker.reply(seq, now))
                .and_then(|bytes| parse_output(&bytes, &observation));
            if let Some(parity) = parity.as_deref_mut() {
                parity.observe(now, &prospects, called.as_deref().ok());
            }
            let instruments: Vec<Instrument> = observation
                .instruments
                .values()
                .map(|i| (*i).clone())
                .collect();
            match called {
                Err(reason) => {
                    *failures.entry(reason).or_default() += 1;
                    if first_failures.len() < 20 {
                        first_failures.push(CallFailure { at_ms: now, reason });
                    }
                }
                Ok(actions) => {
                    let held = portfolio.positions.clone();
                    let before = portfolio.fills.len();
                    let results = apply(
                        &mut portfolio,
                        &|| gate_at,
                        &mut exec,
                        &instruments,
                        actions,
                        &source_sha256,
                        None,
                    )?;
                    for fill in portfolio.fills[before..].iter().filter(|f| !f.buy) {
                        trades.push(Trade {
                            key: fill.instrument.key.clone(),
                            exit_at_ms: gate_at,
                            units: fill.units,
                            // A sell passes the planner check only on a key held before the call.
                            entry_price: held
                                .get(&fill.instrument.key)
                                .ok_or("strategy_replay_trade_mismatch")?
                                .entry,
                            exit_price: fill.price,
                            exit_reason: "strategy",
                            net_pnl: Amount::ZERO,
                        });
                    }
                    for (key, quote) in &exec {
                        depth.insert(key.clone(), quote.clone());
                    }
                    record(gate_at, results, &mut outcomes, &mut refusals);
                }
            }
        }
        let equity = portfolio.equity()?;
        high_water = high_water.max(equity);
        worst_drawdown = worst_drawdown.max(high_water.checked_sub(equity)?);
    }
    if let Some(reason) = stop() {
        return Ok(Err(Stopped {
            reason,
            strategy_calls: calls,
            last_at_ms: last_call_at,
        }));
    }
    portfolio
        .reconcile()
        .map_err(|_| "strategy_replay_reconciliation_failed")?;
    // FIFO net realised P&L per sell fill, after both legs' fees, in fill order.
    let realised: Vec<Amount> = portfolio
        .fills
        .iter()
        .zip(portfolio.realised_net_pnl())
        .filter(|(fill, _)| !fill.buy)
        .map(|(_, pnl)| pnl.ok_or("strategy_replay_pnl_unavailable"))
        .collect::<std::result::Result<_, _>>()?;
    if realised.len() != trades.len() {
        return Err("strategy_replay_trade_mismatch".into());
    }
    for (trade, pnl) in trades.iter_mut().zip(&realised) {
        trade.net_pnl = *pnl;
    }
    let mut net_pnl = Amount::ZERO;
    let mut wins = 0u64;
    for pnl in &realised {
        net_pnl = net_pnl.checked_add(*pnl)?;
        wins += u64::from(*pnl > Amount::ZERO);
    }
    let (mut fees, mut turnover) = (Amount::ZERO, Amount::ZERO);
    for fill in &portfolio.fills {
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
            Amount::from_unsigned(wins).checked_div(Amount::from_unsigned(realised.len() as u64)),
        )?)
    };
    drop(tape);
    let events_sha256 = prefetch.digest();
    let as_of = last_at_ms;
    let unmarked: Vec<&String> = portfolio
        .positions
        .iter()
        .filter(|(key, _)| {
            !depth
                .get(*key)
                .is_some_and(|q| q.fresh(as_of, MAX_FINANCIAL_AGE_MS))
        })
        .map(|(key, _)| key)
        .collect();
    let truncated = refusals.len().saturating_sub(MAX_LISTED);
    refusals.truncate(MAX_LISTED);
    Ok(Ok(json!({
        "abi": ABI,
        "report_version": 1,
        "paper_only": true,
        "source_sha256": source_sha256,
        "parameters": parameters,
        "manifest_sha256": digest(manifest),
        "events_sha256": events_sha256,
        "engine_sha256": nivra_core::replay::engine_fingerprint(),
        "adapter_sha256": adapter_sha256(),
        "worker": {
            "call_deadline_ms": worker_config.call_deadline_ms,
            "memory_mb": worker_config.memory_mb,
            "max_output_bytes": worker_config.max_output_bytes,
            "env_sha256": env_sha256,
            "runner_sha256": super::runner_sha256(),
        },
        "capital": capital,
        "sizing": sizing,
        "costs": costs,
        "tape": {
            "dates": dates,
            "first_at_ms": Some(first_at_ms),
            "last_at_ms": as_of,
            "events": event_count,
            "depth_events": depth_events,
            "strategy_calls": calls,
            "observation_coverage": coverage,
        },
        "summary": {
            "trades": realised.len(),
            "wins": wins,
            "win_rate": win_rate,
            "net_pnl": net_pnl,
            "median_trade": median(realised)?,
            "worst_drawdown": worst_drawdown,
            "fees": fees,
            "turnover": turnover,
            "ending_cash": portfolio.cash,
            "marked_equity": if unmarked.is_empty() { Some(portfolio.equity()?) } else { None },
            "open_positions": portfolio.positions.len(),
            "unmarked_positions": unmarked,
        },
        "trades": trades,
        "fills": portfolio.fills,
        "open_positions": portfolio.positions,
        "action_outcomes": outcomes,
        "refusals": refusals,
        "refusals_truncated": truncated,
        "strategy_failures": failures,
        "first_strategy_failures": first_failures,
    })))
}

fn record(
    now: i64,
    results: Vec<ActionResult>,
    outcomes: &mut BTreeMap<String, usize>,
    refusals: &mut Vec<Refusal>,
) {
    for result in results {
        *outcomes.entry(result.outcome.clone()).or_default() += 1;
        if result.outcome != "filled" && result.outcome != "exit_revised" {
            refusals.push(Refusal {
                at_ms: now,
                index: result.index,
                key: result.key,
                side: result.side,
                reason: result.outcome,
            });
        }
    }
}
