//! The strategy executor (#42). Each sleeve has its own: cash runs the
//! library's active strategy on ranked prospects, options runs a configured
//! reference on the Nifty chain. On each scan the paper controller freezes one
//! observation and calls the strategy on a worker thread, outside the book
//! transaction. Only applying the returned actions takes the
//! transaction, and it validates them again against the book at that moment:
//! the planner checks, then the shared execution gate with the original quote
//! receipts. A failed call produces no actions and never halts the book.
//! Paper only.
use super::*;
use crate::runtime::controller_events::Notify;
use crate::runtime::file_stamp::Cached;
use crate::runtime::options::strategy_view::OptionView;
use crate::runtime::strategy::{
    ActionResult, Market, Observation, Prospect, WorkerConfig, WorkerKey,
    host::StrategyHost,
    selection::{Screen, Selection, executable},
};
use crate::runtime::strategy_library::{
    ChoiceRevision, Library,
    choice::{self, ChoicePolicy, Running},
    reference,
};
use nivra_core::book::SleeveId;
use nivra_core::decision::{
    CurrentReceipt, Intent, ReceiptPolicy, SleeveDecision, SleeveMaster, StrategyCommitId,
};
use nivra_store::sleeve_writer::{self, Assignment};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

mod health;
mod latency;
mod status;
pub(crate) use health::StrategyHealth;
use health::{CallOutcome, HealthRun, Tracker};
pub(in crate::runtime) use status::RunStatus;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// How often the library is read again, so a pin, disable or new entry takes
/// effect without a restart.
const RESOLVE_MS: i64 = 30_000;
/// Maximum buffered no-op call timings before a batched SQLite flush.
const TIMING_FLUSH_BATCH: usize = 128;
/// Least time between journaling the same `(strategy, instrument, outcome)`
/// refusal; pushed depth can re-evaluate the same symbol several times per
/// second, and unfillable limits (such as `price_above_max`) would otherwise
/// flood `strategy_action`, `execution_refusal`, and `ticks`.
const REFUSAL_LOG_COOLDOWN_MS: i64 = 30_000;
/// Actions, refusals and fills the dashboard lists.
const RECENT: usize = 20;
const ACTION_TABLE: &str = "CREATE TABLE IF NOT EXISTS strategy_action(id INTEGER PRIMARY KEY,at INTEGER NOT NULL,observed_at INTEGER NOT NULL,strategy_id TEXT NOT NULL,idx INTEGER NOT NULL,instrument_key TEXT,side TEXT,units INTEGER NOT NULL,outcome TEXT NOT NULL);";
const INSERT_ACTION_SQL: &str = "INSERT INTO strategy_action(at,observed_at,strategy_id,idx,instrument_key,side,units,outcome) VALUES(?,?,?,?,?,?,?,?)";
const INSERT_TICKS_SQL: &str =
    "INSERT INTO ticks(at,receipt,body,event) VALUES(?,NULL,?,'strategy_actions')";

fn is_missing_table(error: &rusqlite::Error) -> bool {
    matches!(error, rusqlite::Error::SqliteFailure(_, Some(msg)) if msg.contains("no such table"))
}

/// Active strategy supervision state for the agent lanes and execution gate.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SupervisionState {
    /// The run id of what the executor runs: an accepted strategy id or a
    /// `fallback:<name>` reference.
    pub active_id: Option<String>,
    /// Strategy execution is on: the desk lane supervises the choice at
    /// the open, before it and on regime changes, even with nothing running.
    pub supervised: bool,
}

/// What the executor would run now when `strategy_execution` is enabled. The
/// library is resolved again only after its published choices change: sources
/// and reports are content-addressed, so the controls and the entry directory
/// name every input.
#[derive(Default)]
pub(crate) struct SupervisionReader(Cached<(ChoiceRevision, ChoicePolicy), SupervisionState>);

impl SupervisionReader {
    pub(crate) fn read(&mut self, c: &Config, cfg: &planner::PlannerConfig) -> SupervisionState {
        if !cfg.runs_strategies() {
            return SupervisionState::default();
        }
        let library = crate::runtime::strategy_library::root(c).map(Library::at);
        let policy = cfg.strategy_policy();
        let key = library
            .as_ref()
            .ok()
            .and_then(|library| library.choice_revision().ok())
            .zip(policy.as_ref().ok().cloned());
        self.0.get(key, || {
            let active_id = library
                .ok()
                .zip(policy.ok())
                .and_then(|(library, policy)| choice::choose(&library, &policy).ok())
                .and_then(|choice| choice.running.map(|running| running.run_id()));
            SupervisionState {
                active_id,
                supervised: true,
            }
        })
    }
}

/// Today's live `strategy_action` outcome counts for `strategy_id`.
pub(crate) fn outcome_counts(db: &Connection, strategy_id: &str) -> BTreeMap<String, u64> {
    let Ok(true) = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='strategy_action')",
        [],
        |r| r.get::<_, bool>(0),
    ) else {
        return BTreeMap::new();
    };
    let Ok(mut stmt) = db.prepare(
        "SELECT outcome, COUNT(*) FROM strategy_action WHERE strategy_id=? GROUP BY outcome",
    ) else {
        return BTreeMap::new();
    };
    let Ok(rows) = stmt.query_map([strategy_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
    }) else {
        return BTreeMap::new();
    };
    rows.flatten()
        .filter_map(|(outcome, count)| u64::try_from(count).ok().map(|n| (outcome, n)))
        .collect()
}

struct Resolution {
    active: Option<Active>,
    reason: Option<&'static str>,
    eligible_strategy_id: Option<String>,
}

struct Active {
    running: Running,
    run_id: String,
    source: Vec<u8>,
    top_n: usize,
    screen: Option<Screen>,
    replay_return_bps: Option<f64>,
}

/// One scan's state, frozen for a call: the ranked prospects, the depth
/// quotes still within two seconds of their original receipt, the book and
/// the tradable instruments.
#[derive(Clone)]
pub(in crate::runtime) struct Frozen {
    pub at_ms: i64,
    pub prospects: Vec<Prospect>,
    pub quotes: BTreeMap<String, Quote>,
    /// Full receipt clock (including transport arrival `sequence`) captured for
    /// each frozen quote so same-millisecond supersession cannot pass
    /// revalidation.
    pub quote_clocks: BTreeMap<String, nivra_core::intraday::Clock>,
    pub universe: BTreeMap<String, Instrument>,
    /// The Nifty chain, in place of prospects, on the options sleeve.
    pub options: Option<Box<OptionView>>,
}

fn sample_quote_clock(
    sample: &nivra_core::execution::Sample,
    quote: &Quote,
) -> nivra_core::intraday::Clock {
    sample
        .intraday
        .as_ref()
        .map(|data| data.clock)
        .filter(|clock| clock.source == quote.source && clock.receipt == quote.receipt)
        .unwrap_or_else(|| quote.clock())
}

impl Frozen {
    /// The options sleeve's frame: the chain the view offers and the holdings.
    pub(in crate::runtime) fn options<'a>(
        scan: &Scanner,
        now: i64,
        p: &Portfolio,
        view: OptionView,
        instrument: impl Fn(&str) -> Option<&'a Instrument>,
    ) -> Self {
        let offered = || {
            view.chain
                .rows
                .iter()
                .map(|row| row.instrument_key.as_str())
        };
        let held = p
            .positions
            .values()
            .filter(|position| position.sleeve == SleeveId::Options)
            .map(|position| position.instrument.key.as_str());
        let mut quotes = BTreeMap::new();
        let mut quote_clocks = BTreeMap::new();
        for key in offered().chain(held) {
            if let Some(quote) = executable(scan, key, now) {
                if let Some(sample) = scan.samples.get(key) {
                    quote_clocks.insert(key.to_owned(), sample_quote_clock(sample, &quote));
                }
                quotes.insert(key.to_owned(), quote);
            }
        }
        Self {
            at_ms: now,
            prospects: Vec::new(),
            quotes,
            quote_clocks,
            universe: offered()
                .filter_map(|key| instrument(key).map(|i| (key.to_owned(), i.clone())))
                .collect(),
            options: Some(Box::new(view)),
        }
    }

    pub(in crate::runtime) fn capture<'a>(
        scan: &Scanner,
        now: i64,
        top_n: usize,
        p: &Portfolio,
        selection: &Selection,
        instrument: impl Fn(&str) -> Option<&'a Instrument>,
        covered: impl Fn(&str) -> bool,
    ) -> Self {
        let prospects = selection.prospects(scan, now, top_n, |key| {
            nivra_core::market::Segment::from_key(key) == Some(nivra_core::market::Segment::NseEq)
                && !p.positions.contains_key(key)
                && covered(key)
        });
        let universe = prospects
            .iter()
            .filter_map(|prospect| instrument(&prospect.key).map(|i| (i.key.clone(), i.clone())))
            .collect();
        let mut quotes = BTreeMap::new();
        let mut quote_clocks = BTreeMap::new();
        for key in prospects.iter().map(|prospect| &prospect.key) {
            if let Some(quote) = executable(scan, key, now) {
                if let Some(sample) = scan.samples.get(key) {
                    quote_clocks.insert(key.clone(), sample_quote_clock(sample, &quote));
                }
                quotes.insert(key.clone(), quote);
            }
        }
        for (key, _) in p
            .positions
            .iter()
            .filter(|(_, position)| position.sleeve == SleeveId::CashIntraday)
        {
            if let Some(sample) = scan.samples.get(key)
                && let Some(quote) = sample.executable.as_ref()
                && quote.fresh(now, nivra_core::market::MAX_FINANCIAL_AGE_MS)
            {
                quote_clocks.insert(key.clone(), sample_quote_clock(sample, quote));
                quotes.insert(key.clone(), quote.clone());
            }
        }
        Self {
            at_ms: now,
            prospects,
            quotes,
            quote_clocks,
            universe,
            options: None,
        }
    }
}

#[derive(Clone)]
struct ActiveMeta {
    run_id: String,
    top_n: usize,
    status_json: Value,
}

struct InFlight {
    worker_key: WorkerKey,
    activation_generation: u64,
    seq: u64,
    strategy_id: String,
    writer: Option<Assignment>,
    observed_at: i64,
    quotes: BTreeMap<String, Quote>,
    quote_clocks: BTreeMap<String, nivra_core::intraday::Clock>,
    instruments: Vec<Instrument>,
    immediate_error: Option<&'static str>,
    commit_id: Option<StrategyCommitId>,
    timing: latency::Timing,
}

struct StrategyBook<'a> {
    db: &'a mut Connection,
    c: &'a Config,
    p: &'a mut Portfolio,
    scan: &'a mut Scanner,
    /// Refuses new buys when the archive or model authority is unavailable.
    buy_gate: Option<&'static str>,
}

pub(in crate::runtime) struct StrategyRun {
    library: Library,
    host: StrategyHost,
    /// The sleeve this run writes, and the reference strategies it may run,
    /// best first, while no accepted one can.
    policy: choice::ChoicePolicy,
    active: Option<Active>,
    known: BTreeMap<WorkerKey, ActiveMeta>,
    resolved_at: Option<i64>,
    choice_revision: Option<ChoiceRevision>,
    writer: Option<Assignment>,
    switch_requested_at: Option<i64>,
    /// Why no accepted version runs: no active entry, a build mismatch, a
    /// stand-down or a library read failure. Set beside a fallback too.
    blocked: Option<&'static str>,
    worker_blocked: Option<&'static str>,
    eligible_strategy_id: Option<String>,
    health: Tracker,
    in_flight: Option<InFlight>,
    /// The failure last journaled, so a repeating one is written once.
    last_failure: Option<String>,
    calls: u64,
    failures: u64,
    skipped: u64,
    no_action_calls: u64,
    last_prospects: usize,
    last_feature_counts: BTreeMap<nivra_core::strategy::Feature, usize>,
    observation_skips: u64,
    last_observation_skip: Option<(String, i64)>,
    dirty: bool,
    last_call_at_ms: Option<i64>,
    /// Buffered no-op call timings flushed with the next book transaction or batch.
    pending_timings: VecDeque<latency::Timing>,
    /// Capacity refusals journaled while the sleeve stays deployed, as
    /// `(strategy, instrument, code)`. Each is written once; repeats wait
    /// until an exit frees room.
    capacity_logged: BTreeSet<(String, String, String)>,
    /// Last journal time of per-symbol execution refusals, as
    /// `(strategy, instrument, code) -> at_ms`.
    refusal_logged: BTreeMap<(String, String, String), i64>,
}

impl StrategyRun {
    pub(in crate::runtime) fn new(
        library: Library,
        worker: WorkerConfig,
        policy: choice::ChoicePolicy,
        notify: Option<Notify>,
    ) -> Self {
        Self {
            library,
            host: StrategyHost::new(worker, notify),
            policy,
            active: None,
            known: BTreeMap::new(),
            resolved_at: None,
            choice_revision: None,
            writer: None,
            switch_requested_at: None,
            blocked: None,
            worker_blocked: None,
            eligible_strategy_id: None,
            health: Tracker::default(),
            in_flight: None,
            last_failure: None,
            calls: 0,
            failures: 0,
            skipped: 0,
            no_action_calls: 0,
            last_prospects: 0,
            last_feature_counts: BTreeMap::new(),
            observation_skips: 0,
            last_observation_skip: None,
            dirty: false,
            last_call_at_ms: None,
            pending_timings: VecDeque::new(),
            capacity_logged: BTreeSet::new(),
            refusal_logged: BTreeMap::new(),
        }
    }

    fn worker_key(source: &[u8], params: &Value) -> Result<WorkerKey> {
        let params_bytes = serde_json::to_vec(params)?;
        Ok(WorkerKey {
            source_sha256: digest(source),
            params_sha256: digest(&params_bytes),
        })
    }

    fn status_json(running: &Running, run_id: &str) -> Value {
        match running {
            Running::Accepted { entry: e, .. } => json!({
                "strategy_id": e.strategy_id, "basis": "accepted", "author": e.author,
                "summary": e.summary, "tape_dates": e.tape_dates,
                "registered_at_ms": e.registered_at_ms,
            }),
            Running::OptionsAccepted(e) => json!({
                "strategy_id": e.strategy_id, "basis": "accepted", "author": e.author,
                "summary": e.summary, "registered_at_ms": e.registered_at_ms,
            }),
            Running::SwingAccepted(e) => json!({
                "strategy_id": e.strategy_id, "basis": "accepted", "author": e.author,
                "anchor_date": e.anchor_date, "summary": e.summary,
                "registered_at_ms": e.registered_at_ms,
            }),
            Running::SwingFallback(reference) => json!({
                "strategy_id": run_id, "basis": "fallback", "name": reference.name,
                "source_sha256": digest(reference.source),
            }),
            Running::Fallback(reference) => json!({
                "strategy_id": run_id, "basis": "fallback", "name": reference.name,
                "source_sha256": digest(reference.source),
            }),
        }
    }

    fn resolve(&self) -> Result<Resolution> {
        let choice = choice::choose(&self.library, &self.policy)?;
        let eligible_strategy_id = choice.eligible_id(&self.library).map(str::to_owned);
        let active = match choice.running {
            Some(running) => Some(Active {
                top_n: running.top_n()?,
                replay_return_bps: health::replay_return_bps(&running),
                screen: Screen::parse(running.params())?,
                run_id: running.run_id(),
                source: running.source(&self.library)?,
                running,
            }),
            None => None,
        };
        Ok(Resolution {
            active,
            reason: choice.reason,
            eligible_strategy_id,
        })
    }

    fn prune_known(&mut self) {
        let live = self.host.live_key().cloned();
        let desired = self.host.desired_key().cloned();
        self.known
            .retain(|key, _| live.as_ref() == Some(key) || desired.as_ref() == Some(key));
    }

    pub(super) fn time_until_due(&self, now: i64) -> Duration {
        if self
            .in_flight
            .as_ref()
            .is_some_and(|flight| flight.immediate_error.is_some())
        {
            return Duration::ZERO;
        }
        let until_refresh = self
            .resolved_at
            .map(|at| at.saturating_add(RESOLVE_MS).saturating_sub(now).max(0) as u64)
            .map_or(Duration::ZERO, Duration::from_millis);
        self.host
            .time_until_due(now)
            .map_or(until_refresh, |d| d.min(until_refresh))
    }

    pub(in crate::runtime) fn set_policy_slot(
        &mut self,
        slot: Option<nivra_core::book::SessionSlot>,
    ) {
        if self.policy.slot != slot {
            self.policy.slot = slot;
            self.resolved_at = None;
            self.choice_revision = None;
        }
    }

    pub(in crate::runtime) fn has_call(&self) -> bool {
        self.in_flight.is_some()
    }

    pub(in crate::runtime) fn last_call_us(&self) -> Option<u64> {
        self.host.last_call_us()
    }

    pub(in crate::runtime) fn host_peak_rss_kib(&self) -> u64 {
        self.host.peak_rss_kib()
    }

    pub(crate) fn desired_id(&self) -> Option<&str> {
        self.active.as_ref().map(|active| active.run_id.as_str())
    }

    pub(in crate::runtime) fn active_stop_bps(&self) -> Option<f64> {
        let params = self.active.as_ref()?.running.params();
        let val = params.get("stop_bps")?;
        val.as_f64()
            .or_else(|| val.as_str().and_then(|s| s.parse().ok()))
            .filter(|v| v.is_finite() && *v > 0.0)
    }

    pub(in crate::runtime) fn screen(&self) -> Option<&Screen> {
        self.active.as_ref()?.screen.as_ref()
    }

    pub(in crate::runtime) fn request_observation(&mut self) {
        if self.dirty && self.has_call() {
            self.skipped += 1;
        }
        self.dirty = true;
    }

    pub(in crate::runtime) fn skip_observation(&mut self, reason: String, now: i64) {
        self.observation_skips += 1;
        self.last_observation_skip = Some((reason, now));
    }

    /// Call the strategy on a ready observation when it has quotes to act on,
    /// otherwise count the observation and record why it could not call.
    pub(in crate::runtime) fn start_observation(
        &mut self,
        frozen: Frozen,
        p: &Portfolio,
        clock: &dyn Fn() -> i64,
    ) {
        if frozen.quotes.is_empty() {
            let reason = if frozen.options.is_some() {
                "no_fresh_option_quotes"
            } else {
                "no_covered_fresh_quotes"
            };
            self.skip_observation(reason.to_owned(), frozen.at_ms);
        } else {
            self.start(frozen, p, clock);
        }
    }

    pub(in crate::runtime) fn take_observation(
        &mut self,
        db: &Connection,
        c: &Config,
        now: i64,
    ) -> Result<Option<usize>> {
        if !self.dirty || self.has_call() {
            return Ok(None);
        }
        let top_n = self.ready(db, c, now)?;
        if top_n.is_some() {
            self.dirty = false;
        }
        Ok(top_n)
    }

    pub(super) fn refresh_choice(
        &mut self,
        db: &Connection,
        c: &Config,
        now: i64,
        changed: bool,
    ) -> Result<()> {
        if changed {
            self.resolved_at = None;
        }
        if self.resolved_at.is_none_or(|at| now - at >= RESOLVE_MS) {
            let expected_writer = match &self.writer {
                Some(writer) => Some(writer.clone()),
                None => sleeve_writer::read(db, self.policy.sleeve)?,
            };
            self.resolved_at = Some(now);
            let previous = self.active.take();
            self.blocked = None;
            self.eligible_strategy_id = None;
            self.choice_revision = None;
            match self
                .library
                .choice_revision()
                .and_then(|revision| self.resolve().map(|resolved| (revision, resolved)))
            {
                Ok((
                    revision,
                    Resolution {
                        active,
                        reason,
                        eligible_strategy_id,
                    },
                )) => {
                    self.eligible_strategy_id = eligible_strategy_id;
                    self.choice_revision = Some(revision);
                    let quiet = matches!(
                        reason,
                        None | Some("no_active_strategy" | "strategy_lane_stood_down")
                    );
                    self.blocked = reason;
                    if let (Some(reason), false) = (reason, quiet || active.is_some()) {
                        self.fail(db, c, now, None, reason)?;
                    }
                    self.active = active;
                }
                Err(error) => {
                    self.blocked = Some("strategy_library_unavailable");
                    let reason = failure_code(error.as_ref());
                    self.fail(db, c, now, None, &reason)?;
                }
            }
            let switched =
                previous.as_ref().map(|active| active.run_id.as_str()) != self.desired_id();
            if switched || self.writer.is_none() {
                self.writer = sleeve_writer::assign(
                    db,
                    self.policy.sleeve,
                    expected_writer.as_ref(),
                    self.desired_id(),
                )?;
                if self.writer.is_none() {
                    self.writer = expected_writer;
                    self.fail(db, c, now, None, "sleeve_writer_stale")?;
                }
            }
            if switched {
                self.health.activate(now);
                self.worker_blocked = None;
                self.switch_requested_at = self.active.as_ref().map(|_| now);
                if self.has_call() {
                    self.record_revoked(db, now)?;
                }
            }
            match &self.active {
                Some(active) => {
                    let key = Self::worker_key(&active.source, active.running.params())?;
                    self.known.insert(
                        key,
                        ActiveMeta {
                            run_id: active.run_id.clone(),
                            top_n: active.top_n,
                            status_json: Self::status_json(&active.running, &active.run_id),
                        },
                    );
                    if let Err(reason) = self
                        .host
                        .sync_desired(Some((&active.source, active.running.params())), now)
                    {
                        let run_id = active.run_id.clone();
                        self.blocked = Some(reason);
                        self.active = None;
                        self.prune_known();
                        self.fail(db, c, now, Some(&run_id), reason)?;
                        return Ok(());
                    }
                }
                None => self.retire_call(db, now)?,
            }
            self.prune_known();
        }
        self.worker_blocked = self.host.advance_activation(now).err();
        if self
            .in_flight
            .as_ref()
            .is_some_and(|flight| flight.activation_generation != self.host.activation_generation())
        {
            self.record_revoked(db, now)?;
        }
        Ok(())
    }

    /// The prospect count for a call to start now, if the live worker is ready.
    pub(in crate::runtime) fn ready(
        &mut self,
        db: &Connection,
        c: &Config,
        now: i64,
    ) -> Result<Option<usize>> {
        self.refresh_choice(db, c, now, false)?;
        if self.active.is_none() {
            return Ok(None);
        }
        if self.in_flight.is_some() {
            return Ok(None);
        }
        match self.host.live_ready(now) {
            Ok(true) => {
                self.prune_known();
                let top_n = self
                    .host
                    .live_key()
                    .and_then(|key| self.known.get(key))
                    .map(|meta| meta.top_n)
                    .or_else(|| self.active.as_ref().map(|a| a.top_n));
                Ok(top_n)
            }
            Ok(false) => Ok(None),
            Err(reason) => {
                self.worker_blocked = Some(reason);
                let run_id = self
                    .host
                    .live_key()
                    .or_else(|| self.host.desired_key())
                    .and_then(|key| self.known.get(key))
                    .map(|meta| meta.run_id.clone())
                    .or_else(|| self.active.as_ref().map(|a| a.run_id.clone()));
                self.fail(db, c, now, run_id.as_deref(), reason)?;
                Ok(None)
            }
        }
    }

    /// Submit `frozen` non-blockingly to the live worker. Call [`Self::ready`] first.
    pub(in crate::runtime) fn start(
        &mut self,
        frozen: Frozen,
        p: &Portfolio,
        clock: &dyn Fn() -> i64,
    ) {
        if self.in_flight.is_some() {
            return;
        }
        let Some(live_key) = self.host.live_key().cloned() else {
            return;
        };
        let Some(meta) = self.known.get(&live_key) else {
            return;
        };
        let strategy_id = meta.run_id.clone();
        let writer = self
            .writer
            .clone()
            .filter(|receipt| receipt.writer() == Some(strategy_id.as_str()));
        if self.desired_id() == Some(strategy_id.as_str())
            && let Some(oldest_stamp) = frozen
                .prospects
                .iter()
                .filter_map(|prospect| frozen.quotes.get(&prospect.key))
                .map(|quote| quote.source.min(quote.receipt))
                .max()
        {
            self.health.prospect(frozen.at_ms, oldest_stamp);
        }
        let mut flight = InFlight {
            worker_key: live_key,
            activation_generation: self.host.activation_generation(),
            seq: 0,
            timing: latency::Timing::new(strategy_id.clone(), frozen.at_ms, &frozen.quotes),
            strategy_id,
            writer,
            observed_at: frozen.at_ms,
            quotes: frozen.quotes,
            quote_clocks: frozen.quote_clocks,
            instruments: Vec::new(),
            immediate_error: None,
            commit_id: None,
        };
        flight.timing.writer_generation = flight.writer.as_ref().map(Assignment::generation);
        let outcome = p
            .segment_fees(self.policy.sleeve.segment())
            .map_err(|_| "paper_costs_required")
            .and_then(|costs| {
                let observation = Observation::new(
                    frozen.at_ms,
                    match &frozen.options {
                        Some(view) => Market::Options(view),
                        None => Market::Cash(&frozen.prospects),
                    },
                    &flight.quotes,
                    p,
                    &frozen.universe,
                    &costs,
                )?;
                flight.instruments = observation.instruments();
                let frame = observation.frame();
                flight.commit_id = Some(StrategyCommitId::new(flight.strategy_id.clone(), &frame));
                let now = clock();
                flight.timing.submitted_at_ms = Some(now);
                self.host.submit_live(frame, now)
            });
        match outcome {
            Ok((activation_generation, seq)) => {
                flight.activation_generation = activation_generation;
                flight.seq = seq;
                flight.timing.switch_requested_at_ms = self.switch_requested_at.take();
            }
            Err(reason) => flight.immediate_error = Some(reason),
        }
        self.last_prospects = frozen.prospects.len();
        self.last_feature_counts.clear();
        for prospect in &frozen.prospects {
            for feature in prospect.features.keys() {
                *self.last_feature_counts.entry(*feature).or_default() += 1;
            }
        }
        self.calls += 1;
        self.last_call_at_ms = Some(frozen.at_ms);
        self.in_flight = Some(flight);
    }

    /// Apply a finished call. `clock` is sampled after the book transaction
    /// begins, so the gate's freshness check uses the time of the fill.
    pub(in crate::runtime) fn poll(
        &mut self,
        db: &mut Connection,
        c: &Config,
        p: &mut Portfolio,
        scan: &mut Scanner,
        clock: &dyn Fn() -> i64,
        buy_gate: Option<&'static str>,
    ) -> Result<()> {
        let Some(flight) = &self.in_flight else {
            return Ok(());
        };
        if flight.activation_generation != self.host.activation_generation() {
            return self.record_revoked(db, clock());
        }
        let (received_at_ms, outcome) = if let Some(reason) = flight.immediate_error {
            (None, Err(reason))
        } else {
            let Some(reply) = self.host.poll_call(&flight.worker_key, flight.seq, clock()) else {
                return Ok(());
            };
            (reply.received_at_ms, reply.actions(&flight.instruments))
        };
        let mut flight = self.in_flight.take().expect("in_flight checked");
        flight.timing.reply_received_at_ms = received_at_ms;
        let outcome = outcome.map_err(str::to_owned);
        match outcome {
            Ok(actions) if actions.is_empty() => {
                self.no_action_calls += 1;
                flight.timing.outcome = "no_actions".into();
                self.push_pending_timing(db, flight.timing)?;
                self.last_failure = None;
                if self.desired_id() == Some(flight.strategy_id.as_str()) {
                    self.health
                        .completed(CallOutcome::returned(Vec::new(), false));
                }
            }
            Ok(actions) => {
                match self.apply_cycle(
                    StrategyBook {
                        db,
                        c,
                        p,
                        scan,
                        buy_gate,
                    },
                    &mut flight,
                    actions,
                    clock,
                ) {
                    Ok(Some((results, deployed))) => {
                        self.last_failure = None;
                        self.health
                            .completed(CallOutcome::returned(results, deployed));
                    }
                    Ok(None) => {}
                    Err(error) => self.record_failed_call(
                        db,
                        c,
                        clock(),
                        flight,
                        &failure_code(error.as_ref()),
                    )?,
                }
            }
            Err(reason) => self.record_failed_call(db, c, clock(), flight, &reason)?,
        }
        Ok(())
    }

    fn push_pending_timing(&mut self, db: &mut Connection, timing: latency::Timing) -> Result<()> {
        if self.pending_timings.len() >= latency::CALL_WINDOW {
            self.pending_timings.pop_front();
        }
        self.pending_timings.push_back(timing);
        if self.pending_timings.len() >= TIMING_FLUSH_BATCH {
            latency::flush_in_tx(db, self.policy.sleeve, &mut self.pending_timings, None)?;
        }
        Ok(())
    }

    fn record_failed_call(
        &mut self,
        db: &mut Connection,
        c: &Config,
        now: i64,
        mut flight: InFlight,
        reason: &str,
    ) -> Result<()> {
        flight.timing.outcome = reason.to_owned();
        latency::flush_in_tx(
            db,
            self.policy.sleeve,
            &mut self.pending_timings,
            Some(&flight.timing),
        )?;
        if reason != "strategy_activation_stale"
            && self.desired_id() == Some(flight.strategy_id.as_str())
        {
            self.health.completed(CallOutcome::Failed);
        }
        self.fail(db, c, now, Some(&flight.strategy_id), reason)
    }

    pub(in crate::runtime) fn retire_call(&mut self, db: &Connection, now: i64) -> Result<()> {
        if self.has_call() {
            self.record_revoked(db, now)?;
        } else if !self.pending_timings.is_empty() {
            latency::record_batch(db, self.policy.sleeve, &self.pending_timings, None)?;
            self.pending_timings.clear();
        }
        self.host.sync_desired(None, now)?;
        self.active = None;
        self.switch_requested_at = None;
        self.dirty = false;
        self.known.clear();
        Ok(())
    }

    fn record_revoked(&mut self, db: &Connection, now: i64) -> Result<()> {
        let mut flight = self.in_flight.take().expect("in_flight checked");
        flight.timing.reply_received_at_ms = self
            .host
            .poll_call(&flight.worker_key, flight.seq, now)
            .and_then(|reply| reply.received_at_ms);
        flight.timing.outcome = "strategy_activation_stale".into();
        latency::record_batch(
            db,
            self.policy.sleeve,
            &self.pending_timings,
            Some(&flight.timing),
        )?;
        self.pending_timings.clear();
        Ok(())
    }

    /// Journal a failure and note it in the day's diagnostics, once per
    /// change of reason. The book is left as it was.
    pub(super) fn fail(
        &mut self,
        db: &Connection,
        c: &Config,
        now: i64,
        strategy_id: Option<&str>,
        reason: &str,
    ) -> Result<()> {
        self.failures += 1;
        if self.last_failure.as_deref() == Some(reason) {
            return Ok(());
        }
        self.last_failure = Some(reason.to_owned());
        let reason = diagnostics::code(reason);
        db.execute(
            "INSERT INTO ticks(at,receipt,body,event) VALUES(?,NULL,?,'strategy_failure')",
            rusqlite::params![
                now,
                json!({"sleeve":self.policy.sleeve,"strategy_id":strategy_id,"reason":reason})
                    .to_string()
            ],
        )?;
        diagnostics::note(
            &c.directory,
            now,
            "failure",
            json!({"stage":"strategy","sleeve":self.policy.sleeve,"strategy_id":strategy_id,"reason":reason,"script_error":self.host.script_error()}),
        );
        Ok(())
    }

    pub(super) fn health(
        &mut self,
        p: &Portfolio,
        now: i64,
        session: std::ops::Range<i64>,
    ) -> StrategyHealth {
        self.health.snapshot(
            HealthRun {
                active: self.active.as_ref(),
                blocked_reason: self.worker_blocked.or(self.blocked),
                eligible_strategy_id: self.eligible_strategy_id.as_deref(),
                portfolio: p,
                session,
            },
            now,
        )
    }

    /// The run's status as it stands in memory. [`RunStatus::json`] adds the
    /// rows the book and the library hold, off the controller thread.
    pub(in crate::runtime) fn status(&self) -> RunStatus {
        let live_meta = self.host.live_key().and_then(|key| self.known.get(key));
        let state = if self.in_flight.is_some() {
            "calling"
        } else if live_meta.is_some() || self.active.is_some() {
            "ready"
        } else {
            "blocked"
        };
        let live_id = live_meta
            .map(|m| m.run_id.clone())
            .or_else(|| self.active.as_ref().map(|a| a.run_id.clone()));
        let strategy = live_meta.map(|m| m.status_json.clone()).or_else(|| {
            self.active
                .as_ref()
                .map(|a| Self::status_json(&a.running, &a.run_id))
        });
        let head = json!({
            "enabled": true,
            "state": state,
            "reason": self.blocked,
            "strategy": strategy,
            "fallback": self.policy.fallback,
            "activation_generation": self.host.activation_generation(),
            "pool_size": self.host.pool_len(),
            "script_error": self.host.script_error(),
            "last_call_us": self.host.last_call_us(),
            "calls": self.calls, "failures": self.failures, "skipped": self.skipped,
            "no_action_calls": self.no_action_calls, "last_prospects": self.last_prospects,
            "last_feature_counts": self.last_feature_counts,
            "observation_skips": self.observation_skips,
            "last_observation_skip": self.last_observation_skip.as_ref().map(|(reason, at_ms)| json!({"reason": reason, "at_ms": at_ms})),
            "last_call_at_ms": self.last_call_at_ms, "last_failure": self.last_failure,
        });
        RunStatus {
            head,
            sleeve: self.policy.sleeve,
            live_id,
            library: self.library.clone(),
            pending_timings: self.pending_timings.clone(),
        }
    }

    /// Apply one call's actions in a book transaction. Returns the results
    /// and whether the sleeve is deployed after them (see
    /// [`Portfolio::sleeve_deployed`]): its capacity refusals are then
    /// journaled once each and kept out of the health refusal rate.
    fn apply_cycle(
        &mut self,
        book: StrategyBook<'_>,
        flight: &mut InFlight,
        actions: Vec<Value>,
        clock: &dyn Fn() -> i64,
    ) -> Result<Option<(Vec<ActionResult>, bool)>> {
        let StrategyBook {
            db,
            c,
            p,
            scan,
            buy_gate,
        } = book;
        let sleeve = self.policy.sleeve;
        let strategy_id = &flight.strategy_id;
        let observed_at = flight.observed_at;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let lock_at = clock();
        flight.timing.book_locked_at_ms = Some(lock_at);
        if flight.activation_generation != self.host.activation_generation() {
            return Err("strategy_activation_stale".into());
        }
        if self.desired_id() != Some(strategy_id.as_str())
            || self.choice_revision.as_ref() != Some(&self.library.choice_revision()?)
        {
            return Err("strategy_activation_stale".into());
        }
        let commit_id = flight
            .commit_id
            .as_ref()
            .ok_or("strategy_commit_identity_missing")?;
        let writer_refusal =
            sleeve_writer::refusal(&tx, sleeve, strategy_id, flight.writer.as_ref())?;
        if !nivra_store::strategy_commit::claim(&tx, commit_id)? {
            return Ok(None);
        }
        ensure_actions(&tx)?;
        let now = clock();
        let outcome = SleeveDecision {
            book: p.clone(),
            master: SleeveMaster::at(sleeve, observed_at, &flight.instruments)?,
            observed_quotes: std::mem::take(&mut flight.quotes),
            intents: actions.into_iter().map(Intent::from).collect(),
            run: strategy_id,
            buy_gate: writer_refusal.or(buy_gate),
            decision_at_ms: lock_at,
            receipt_policy: ReceiptPolicy::paper(),
        }
        .evaluate(
            |key| {
                let sample = scan.samples.get(key)?;
                let quote = sample.executable.as_ref()?;
                if flight
                    .quote_clocks
                    .get(key)
                    .is_some_and(|observed| *observed != sample_quote_clock(sample, quote))
                {
                    return None;
                }
                Some(CurrentReceipt {
                    quote,
                    available_at_ms: quote.receipt,
                })
            },
            clock,
        )?;
        let results = outcome.actions;
        let next = outcome.book;
        let remaining = outcome.quotes;
        let deployed = next.sleeve_deployed(sleeve, now)?;
        let mut capacity_logged = if deployed {
            self.capacity_logged.clone()
        } else {
            BTreeSet::new()
        };
        let mut refusal_logged = self.refusal_logged.clone();
        let mutated = results
            .iter()
            .any(|r| matches!(r.outcome.as_str(), "filled" | "exit_revised"));
        let mut logged_any = false;
        {
            let mut insert_action = match tx.prepare(INSERT_ACTION_SQL) {
                Ok(stmt) => stmt,
                Err(ref error) if is_missing_table(error) => {
                    tx.execute_batch(ACTION_TABLE)?;
                    tx.prepare(INSERT_ACTION_SQL)?
                }
                Err(error) => return Err(error.into()),
            };
            for result in &results {
                let ActionResult {
                    index,
                    key,
                    side,
                    units,
                    outcome,
                    max_price,
                    refused,
                    gate_at_ms,
                } = result;
                if let Some((quote, decided_at_ms)) = key
                    .as_ref()
                    .and_then(|key| remaining.get(key))
                    .zip(*gate_at_ms)
                {
                    flight.timing.gates.push(latency::GateTime {
                        index: *index,
                        quote: quote.into(),
                        decided_at_ms,
                    });
                }
                let at = gate_at_ms.unwrap_or(now);
                if deployed && result.capacity_refusal() {
                    if !capacity_logged.insert((
                        strategy_id.clone(),
                        key.clone().unwrap_or_default(),
                        outcome.clone(),
                    )) {
                        continue;
                    }
                } else if !matches!(outcome.as_str(), "filled" | "exit_revised")
                    && !allow_refusal_log(
                        &mut refusal_logged,
                        (
                            strategy_id.clone(),
                            key.clone().unwrap_or_default(),
                            outcome.clone(),
                        ),
                        at,
                    )
                {
                    continue;
                }
                logged_any = true;
                insert_action.execute(rusqlite::params![
                    at,
                    observed_at,
                    strategy_id,
                    *index as i64,
                    key,
                    side,
                    *units as i64,
                    outcome
                ])?;
                if let (Some(refused), Some(key), Some(side), Some(max_price)) =
                    (refused, key, side, max_price)
                {
                    let action = RefusedAction {
                        side,
                        instrument_key: key,
                        units: *units,
                        max_price: max_price.amount().to_string(),
                    };
                    let source = RefusalSource::Strategy {
                        id: strategy_id,
                        observed_at,
                    };
                    record_refusal(&tx, at, source, *index, &action, refused)?;
                }
            }
        }
        if logged_any || mutated {
            tx.execute(
                INSERT_TICKS_SQL,
                rusqlite::params![
                    now,
                    json!({"sleeve":sleeve,"strategy_id":strategy_id,"observed_at_ms":observed_at,
                    "master_revision":outcome.master_revision,
                    "basis":if choice::is_fallback(strategy_id) { "fallback" } else { "accepted" },
                    "outcomes":results.iter().map(|r| r.outcome.as_str()).collect::<Vec<_>>()})
                    .to_string()
                ],
            )?;
            book_db::save_tx(&tx, &book_binding(c)?, c, &next, now)?;
            flight.timing.outcome = "actions_evaluated".into();
            latency::record_batch(
                &tx,
                self.policy.sleeve,
                &self.pending_timings,
                Some(&flight.timing),
            )?;
            tx.commit()?;
            self.pending_timings.clear();
        } else {
            drop(tx);
            flight.timing.outcome = "refusals_throttled".into();
            self.push_pending_timing(db, flight.timing.clone())?;
        }
        for (key, quote) in &remaining {
            if let Some(sample) = scan.samples.get_mut(key)
                && sample.executable.as_ref().is_some_and(|current| {
                    flight
                        .quote_clocks
                        .get(key)
                        .is_none_or(|observed| *observed == sample_quote_clock(sample, current))
                })
                && let Some(current) = sample.executable.as_mut()
            {
                nivra_core::decision::sync_remaining_depth(current, quote);
            }
        }
        *p = next;
        self.capacity_logged = capacity_logged;
        self.refusal_logged = refusal_logged;
        Ok(Some((results, deployed)))
    }
}

/// True when a per-symbol execution refusal should be journaled at `now`;
/// repeats within the cooldown are skipped. Expired entries are pruned.
fn allow_refusal_log(
    logged: &mut BTreeMap<(String, String, String), i64>,
    key: (String, String, String),
    now: i64,
) -> bool {
    logged.retain(|_, at| now.saturating_sub(*at) < REFUSAL_LOG_COOLDOWN_MS);
    if logged.contains_key(&key) {
        return false;
    }
    logged.insert(key, now);
    true
}

/// One sleeve's latest strategy actions with their outcomes, newest first. A
/// book that never ran a strategy has none. Only a shipped options reference
/// or an accepted options version (`accepted_options`) trades options, so its
/// run id names the sleeve.
pub(super) fn recent_actions(
    db: &Connection,
    sleeve: SleeveId,
    accepted_options: &[String],
) -> Result<Vec<Value>> {
    let present: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='strategy_action')",
        [],
        |r| r.get(0),
    )?;
    if !present {
        return Ok(Vec::new());
    }
    let mut rows = db.prepare(
        "SELECT at,observed_at,strategy_id,idx,instrument_key,side,units,outcome FROM strategy_action WHERE (strategy_id IN (SELECT value FROM json_each(?)))=? ORDER BY id DESC LIMIT ?",
    )?;
    let mut options = reference::run_ids(SleeveId::Options);
    options.extend_from_slice(accepted_options);
    let options = serde_json::to_string(&options)?;
    let rows = rows
        .query_map(
            rusqlite::params![options, sleeve == SleeveId::Options, RECENT as i64],
            |r| {
                Ok(json!({
                    "at_ms": r.get::<_, i64>(0)?, "observed_at_ms": r.get::<_, i64>(1)?,
                    "strategy_id": r.get::<_, String>(2)?, "index": r.get::<_, i64>(3)?,
                    "instrument_key": r.get::<_, Option<String>>(4)?,
                    "side": r.get::<_, Option<String>>(5)?, "units": r.get::<_, i64>(6)?,
                    "outcome": r.get::<_, String>(7)?,
                }))
            },
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizing_refusals_are_deduped_per_symbol_with_a_cooldown() {
        let mut logged = BTreeMap::new();
        let key = |symbol: &str, code: &str| {
            (
                "fallback:vwap_trend".to_owned(),
                symbol.to_owned(),
                code.to_owned(),
            )
        };
        let at = 1_795_000_000_000_i64;
        assert!(allow_refusal_log(
            &mut logged,
            key("WAKEFIT", "size_below_min_order"),
            at
        ));
        assert!(allow_refusal_log(
            &mut logged,
            key("WAKEFIT", "price_above_max"),
            at
        ));
        // Six pushed-depth evaluations inside one second journal once per code.
        for step in 1..=5 {
            assert!(!allow_refusal_log(
                &mut logged,
                key("WAKEFIT", "size_below_min_order"),
                at + step * 160
            ));
            assert!(!allow_refusal_log(
                &mut logged,
                key("WAKEFIT", "price_above_max"),
                at + step * 160
            ));
        }
        // Another symbol is unaffected, and the same symbol logs again after
        // the cooldown expires.
        assert!(allow_refusal_log(
            &mut logged,
            key("OTHER", "size_below_min_order"),
            at + 800
        ));
        assert!(allow_refusal_log(
            &mut logged,
            key("WAKEFIT", "price_above_max"),
            at + REFUSAL_LOG_COOLDOWN_MS
        ));
    }

    #[test]
    fn sample_quote_clock_preserves_same_ms_frame_sequence_identity() {
        let now = 1_797_829_000_000_i64;
        let quote = Quote {
            bid: Price::parse("100.00").unwrap(),
            ask: Price::parse("100.05").unwrap(),
            bid_units: 100,
            deeper_bids: Vec::new(),
            ask_units: 100,
            source: now,
            receipt: now,
        };
        let mut sample = nivra_core::execution::Sample::default();
        let make = |sequence| {
            nivra_core::intraday::Features::reduce(nivra_core::intraday::Receipt {
                clock: nivra_core::intraday::Clock {
                    source: now,
                    receipt: now,
                    sequence,
                },
                vwap: None,
                volume: None,
                buy_quantity: None,
                sell_quantity: None,
                touch: Some(quote.clone()),
                levels: nivra_core::intraday::Levels::default(),
            })
        };
        sample.observe_intraday(make(1));
        let first = sample_quote_clock(&sample, &quote);
        assert_eq!(first.sequence, 1);

        let replaced = sample.observe_intraday(make(2));
        assert!(replaced);
        let second = sample_quote_clock(&sample, &quote);
        assert_eq!(second.sequence, 2);
        assert_ne!(first, second);
    }
}
