//! A diagnostic comparison: which of the strategies the book could run today
//! did best on the tape the session already produced.
//!
//! The roster, the incumbent, the money, the costs, the policy, the worker and
//! the book's data identity are frozen before the pass starts. Every leg then
//! runs over one read of the same tape, and the one record that answers the
//! request carries every leg's outcome, refusals included. Nothing here grades
//! a candidate: no split, no held-out date, no acceptance verdict and no library
//! registration. A caller that wants a version qualified calls `backtest`, whose
//! one-shot ledger is untouched by this path.
//!
//! Dates qualification has reserved or spent are sealed to this path whatever
//! arguments the caller passes, and both stores are read for them. Admission
//! happens before any read of the tape.
use super::strategy_replay::Tape;
use crate::runtime::harness::research::CandidateStrategySettings;
use crate::runtime::paper_replay::{
    ArchiveWindow, TapeBoundary, archive_window_tape, execution_tape_bounded_with_stop,
};
use crate::runtime::planner::PlannerConfig;
use crate::runtime::strategy::{self, replay};
use crate::runtime::strategy_library::{self, Library, choice, reference};
use crate::runtime::{Config, Result};
use chrono::NaiveDate;
use nivra_core::{
    execution::{ExecutionSettings, ExitPolicy},
    finance::Amount,
    finance::CostStack,
    replay::digest,
    sleeve::SizingPolicy,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Legs one batch compares: the incumbent and the alternatives measured
/// against it. It bounds one pass over the tape.
pub(crate) const MAX_LEGS: usize = 4;

/// The tape a diagnostic may read: the session's own quotes, which the paper
/// controller has already received. Diagnostic evidence is what the book
/// observed, never a window a caller opens for it.
const EVIDENCE: &str = "forward_session_tape";

/// A comparison asked for a date qualification reserved or already graded.
pub(crate) const SEALED: &str = "comparison_window_protected";

pub(crate) fn policy_sha256(c: &Config, planner_sha256: &str) -> Result<String> {
    Ok(digest(&crate::canonical_json::bytes(&json!({
        "planner_sha256": planner_sha256,
        "capital": c.sleeves.cash_intraday.capital,
        "sizing": c.sleeves.cash_intraday.sizing.clone(),
        "costs": c.paper_costs,
        "execution": c.execution,
    }))?))
}

/// One strategy in the roster, named by the run id its actions carry.
#[derive(Clone, Debug)]
pub(crate) struct Leg {
    pub run_id: String,
    pub source: Vec<u8>,
    pub params: Value,
    pub top_n: usize,
}

/// The book's data identity, frozen when the caller submitted the comparison.
/// It bounds the tape read to the journal rows committed by then, so a receipt
/// or a backfill written afterwards cannot change which rows a leg traded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Data {
    /// The session the book trades now, whose journal this reads.
    pub session: NaiveDate,
    /// The session before it, which the journal may still hold.
    pub previous_session: NaiveDate,
    /// The submission's wall clock: a row stamped later is out of reach.
    pub cutoff_ms: i64,
    /// The journal's highest tick id at submission. Bounding by row id rather
    /// than by time keeps every receipt's own `at`/`receipt` pair intact.
    pub max_tick_id: Option<i64>,
    /// The market archive's highest quote receipt id at submission, when the
    /// book has an archive. It freezes an archive tape as the tick id freezes
    /// a journal tape.
    #[serde(default)]
    pub max_receipt_id: Option<i64>,
}

impl Data {
    /// Freeze the identity from the journal as it stands now. A book with no
    /// journal has no evidence to compare, which is a refusal, not an empty
    /// tape.
    pub(crate) fn freeze(c: &Config, now: i64) -> Self {
        Self {
            session: c.session,
            previous_session: c.previous_session,
            cutoff_ms: now,
            max_tick_id: crate::runtime::paper_replay::journal_watermark(&c.directory)
                .ok()
                .flatten(),
            max_receipt_id: c.market_archive.as_ref().and_then(|archive| {
                let mut db = crate::runtime::market_archive::connect(archive).ok()?;
                nivra_store::market_archive::quote_watermark(&mut db).ok()
            }),
        }
    }

    fn boundary(self, include_previous: bool) -> Option<TapeBoundary> {
        Some(TapeBoundary::frozen(
            self.cutoff_ms,
            self.max_tick_id?,
            if include_previous {
                self.previous_session
            } else {
                self.session
            },
            self.session,
        ))
    }
}

/// The inputs a batch runs under. Frozen before the pass, hashed into every
/// answer, and never widened afterwards.
#[derive(Clone, Debug)]
pub(crate) struct Plan {
    /// The incumbent first, then the alternatives it is measured against.
    pub legs: Vec<Leg>,
    pub capital: Amount,
    pub costs: CostStack,
    pub sizing: SizingPolicy,
    pub exit_policy: Option<ExitPolicy>,
    pub risk_policy: Option<nivra_core::risk::RiskPolicy>,
    pub execution: ExecutionSettings,
    pub policy_sha256: String,
    pub worker: strategy::WorkerConfig,
    pub decision_latency_ms: Option<i64>,
    /// The strategy window the caller asked for. The tape bounds it further.
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
    pub data: Data,
}

impl Plan {
    pub(crate) fn incumbent(&self) -> &str {
        self.legs.first().map_or("", |leg| leg.run_id.as_str())
    }

    /// The frozen inputs as one hash, data identity included. Every answer
    /// names it, so a caller reads a batch only if it was frozen for the roster,
    /// money and rows it asked for.
    pub(crate) fn sha256(&self, settings: &CandidateStrategySettings) -> Result<String> {
        let legs: Vec<Value> = self
            .legs
            .iter()
            .map(|leg| {
                json!({"run_id":leg.run_id,"source_sha256":digest(&leg.source),
                    "params":leg.params,"top_n":leg.top_n})
            })
            .collect();
        let frozen = json!({
            "legs": legs,
            "incumbent": self.incumbent(),
            "capital": self.capital,
            "costs": self.costs,
            "sizing": self.sizing,
            "exit_policy": self.exit_policy,
            "risk_policy": self.risk_policy,
            "execution": self.execution,
            "policy_sha256": self.policy_sha256,
            "worker": self.worker,
            "limits": {
                "max_quote_events": settings.max_quote_events,
                "max_observations": settings.max_observations,
                "max_tape_bytes": settings.max_tape_bytes,
                "max_wall_ms": settings.max_wall_ms,
            },
            "decision_latency_ms": self.decision_latency_ms,
            "from_ms": self.from_ms,
            "to_ms": self.to_ms,
            "data": self.data,
        });
        Ok(digest(&crate::canonical_json::bytes(&frozen)?))
    }

    pub(crate) fn parameters(&self, leg: &Leg, window: &Window) -> replay::Parameters {
        replay::Parameters {
            version: 1,
            capital: Some(self.capital),
            costs: Some(self.costs.clone()),
            sizing: Some(self.sizing.clone()),
            exit_policy: self.exit_policy.clone(),
            risk_policy: self.risk_policy.clone(),
            params: leg.params.clone(),
            top_n: leg.top_n,
            decision_latency_ms: self.decision_latency_ms,
            from_ms: Some(window.from_ms),
            to_ms: Some(window.to_ms),
        }
    }
}

/// What the tape covers, as measured from its manifest: never what the caller
/// claimed, so a caller cannot widen the window its strategies trade.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Window {
    pub from_day: NaiveDate,
    pub to_day: NaiveDate,
    pub from_ms: i64,
    pub to_ms: i64,
}

/// The dates qualification has sealed: confirmation windows a campaign
/// reserved, whichever segment owns them, and held-out dates the library
/// already graded. A diagnostic reads neither, and reads them by date rather
/// than by strategy, so a second caller with different arguments is refused the
/// same way.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Protection {
    pub reserved: Vec<(NaiveDate, NaiveDate)>,
    pub spent: Vec<NaiveDate>,
}

impl Protection {
    /// Read both stores, whichever switches are on. The reservation lives in
    /// the research record, so it is sealed even with the loop switched off; a
    /// store this cannot read is an error rather than an empty answer.
    pub(crate) fn load(c: &Config) -> Result<Self> {
        Ok(Self {
            reserved: crate::runtime::autoresearch::sealed_windows(c)?,
            spent: Library::at(strategy_library::root(c)?).spent_holdout_dates()?,
        })
    }

    pub(crate) fn seals(&self, day: NaiveDate) -> bool {
        self.spent.contains(&day)
            || self
                .reserved
                .iter()
                .any(|(from, to)| *from <= day && *to >= day)
    }

    /// The refusal the dates a caller named earn. Both endpoints are checked,
    /// not the first one: a caller may name a clear start and a sealed end.
    pub(crate) fn refuses_named(
        &self,
        from_ms: Option<i64>,
        to_ms: Option<i64>,
    ) -> Option<&'static str> {
        let from = from_ms.and_then(nivra_core::time::ist_date_opt);
        let to = to_ms.and_then(nivra_core::time::ist_date_opt);
        let sealed = match (from, to) {
            (Some(from), Some(to)) => self.seals_day_range(from, to),
            (Some(day), None) | (None, Some(day)) => self.seals(day),
            (None, None) => false,
        };
        sealed.then_some(SEALED)
    }

    /// The refusal the active session earns, known before anything is read.
    /// When only `previous_session` is sealed, the tape read clips to
    /// `session` so a spent prior holdout does not block today's comparison.
    pub(crate) fn refuses_sessions(&self, data: Data) -> Option<&'static str> {
        self.seals(data.session).then_some(SEALED)
    }

    /// The refusal any date range earns.
    pub(crate) fn refuses_day_range(&self, from: NaiveDate, to: NaiveDate) -> Option<&'static str> {
        self.seals_day_range(from, to).then_some(SEALED)
    }

    /// The refusal the measured window earns, after the tape is read.
    pub(crate) fn refuses_cover(&self, window: &Window) -> Option<&'static str> {
        self.refuses_day_range(window.from_day, window.to_day)
    }

    fn seals_day_range(&self, from: NaiveDate, to: NaiveDate) -> bool {
        self.reserved
            .iter()
            .any(|(start, end)| *start <= to && *end >= from)
            || self.spent.iter().any(|day| (from..=to).contains(day))
    }
}

/// What one leg produced.
#[derive(Clone, Debug)]
pub(crate) enum LegOutcome {
    /// The leg's own report, kept by content hash.
    Report { sha256: String, report: Value },
    /// No report: the code that stopped this leg alone.
    Refused(String),
}

/// What a finished batch says about the incumbent. A batch that refused a leg,
/// lost one, or produced reports that cannot be compared keeps the incumbent
/// and names why; only complete comparable evidence can name a challenger, and
/// the incumbent still runs until the lane selects.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Retention {
    pub keep: String,
    /// The leg ahead of the incumbent, when one is ahead on comparable evidence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub challenger: Option<String>,
    pub reason: String,
}

impl Retention {
    fn keep(incumbent: &str, reason: &str) -> Self {
        Self {
            keep: incumbent.to_owned(),
            challenger: None,
            reason: reason.to_owned(),
        }
    }
}

/// The host's reading of one finished batch. Comparability comes first: a
/// missing or malformed summary, a window or coverage the legs disagree on or zero
/// evidence is not support for a challenger.
pub(crate) fn retention(plan: &Plan, outcomes: &[(String, LegOutcome)]) -> Retention {
    let incumbent = plan.incumbent();
    let nets = match comparable(plan, outcomes) {
        Ok(nets) => nets,
        Err(reason) => return Retention::keep(incumbent, reason),
    };
    let mut nets = nets.into_iter();
    let (Some(held), rest) = (nets.next(), nets) else {
        return Retention::keep(incumbent, "comparison_incomplete");
    };
    let best = plan
        .legs
        .iter()
        .skip(1)
        .zip(rest)
        .filter(|(_, net)| *net > held)
        .max_by(|left, right| left.1.cmp(&right.1))
        .map(|(leg, _)| leg.run_id.clone());
    match best {
        Some(challenger) => Retention {
            keep: incumbent.to_owned(),
            challenger: Some(challenger),
            reason: "challenger_ahead".into(),
        },
        None => Retention::keep(incumbent, "incumbent_best"),
    }
}

/// A leg's result after costs, with what it still holds valued at the last bid
/// its tape recorded for each name. A cash strategy holds something through most
/// of a session, so a comparison that waited for every leg to be flat could not
/// answer before the close. Every leg is valued by the same rule, and the mark
/// is never a price anything fills at. A flat leg's value is its `net_pnl`.
pub(crate) fn net_with_open_marks(report: &Value) -> Option<Amount> {
    let amount = |value: &Value| serde_json::from_value::<Amount>(value.clone()).ok();
    let mut net = amount(&report["summary"]["ending_cash"])?
        .checked_sub(amount(&report["capital"])?)
        .ok()?;
    for position in report["open_positions"].as_object()?.values() {
        let units = Amount::from_unsigned(position["units"].as_u64()?);
        net = net
            .checked_add(amount(&position["mark"])?.checked_mul(units).ok()?)
            .ok()?;
    }
    Some(net)
}

/// One leg's after-cost net, in roster order, or the reason the batch as a
/// whole cannot be compared.
fn comparable(
    plan: &Plan,
    outcomes: &[(String, LegOutcome)],
) -> std::result::Result<Vec<Amount>, &'static str> {
    if outcomes.len() != plan.legs.len()
        || plan
            .legs
            .iter()
            .any(|leg| !outcomes.iter().any(|(id, _)| *id == leg.run_id))
    {
        return Err("comparison_incomplete");
    }
    let mut nets = Vec::with_capacity(plan.legs.len());
    let mut shape = None;
    for leg in &plan.legs {
        let Some((_, LegOutcome::Report { report, .. })) =
            outcomes.iter().find(|(id, _)| *id == leg.run_id)
        else {
            return Err("comparison_incomplete");
        };
        let tape = report["tape"]
            .as_object()
            .ok_or("comparison_summary_malformed")?;
        let net = net_with_open_marks(report).ok_or("comparison_summary_malformed")?;
        let events = tape.get("events").and_then(Value::as_u64).unwrap_or(0);
        let calls = tape
            .get("strategy_calls")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let coverage = tape.get("observation_coverage");
        if events == 0
            || calls == 0
            || coverage
                .and_then(|coverage| coverage["calls_with_fresh_quote"].as_u64())
                .unwrap_or(0)
                == 0
        {
            return Err("comparison_zero_evidence");
        }
        if !report["strategy_failures"]
            .as_object()
            .is_some_and(|failures| failures.is_empty())
        {
            return Err("comparison_strategy_failures");
        }
        // The legs must have read one dataset: the same dates, the same
        // manifest and the same number of eligible events. Their call counts
        // differ by design, since each ran its own strategy over that tape.
        let covered = (
            tape.get("dates")
                .and_then(Value::as_array)
                .filter(|dates| !dates.is_empty())
                .ok_or("comparison_zero_evidence")?,
            report["manifest_sha256"]
                .as_str()
                .ok_or("comparison_summary_malformed")?,
            report["events_sha256"]
                .as_str()
                .ok_or("comparison_summary_malformed")?,
            tape.get("first_at_ms")
                .and_then(Value::as_i64)
                .ok_or("comparison_summary_malformed")?,
            tape.get("last_at_ms")
                .and_then(Value::as_i64)
                .ok_or("comparison_summary_malformed")?,
            events,
        );
        match &shape {
            None => shape = Some(covered),
            Some(first) if *first != covered => {
                return Err("comparison_window_mismatch");
            }
            Some(_) => {}
        }
        nets.push(net);
    }
    Ok(nets)
}

/// The one host record a comparison publishes. Every path — no compute slot,
/// refused before the tape, sealed, stopped, finished — answers with this shape,
/// so a reader never has to guess whether a batch is complete, and the record is
/// written once into the job file.
struct Reply<'a> {
    incumbent: &'a str,
    plan_sha256: &'a str,
    status: &'a str,
    reason: Option<&'a str>,
    data: Option<Data>,
    window: Option<Window>,
    legs: Option<Vec<Value>>,
    retention: Retention,
}

impl Reply<'_> {
    fn value(self) -> Value {
        let mut record = json!({
            "status": self.status,
            "evidence": EVIDENCE,
            "abi": strategy::ABI,
            "plan_sha256": self.plan_sha256,
            "incumbent": self.incumbent,
            "retention": self.retention,
            "graded": false,
            "registered": false,
            "paper_only": true,
        });
        if let Some(reason) = self.reason {
            record["reason"] = json!(reason);
        }
        if let Some(data) = self.data {
            record["data"] = json!(data);
        }
        if let Some(window) = self.window {
            record["window"] = json!(window);
        }
        if let Some(legs) = self.legs {
            record["legs"] = json!(legs);
        }
        record
    }
}

/// A job that ran no leg at all, with the incumbent the book keeps.
pub(crate) fn refusal(incumbent: &str, plan_sha256: &str, reason: &str) -> Value {
    Reply {
        incumbent,
        plan_sha256,
        status: "not_dispatched",
        reason: Some(reason),
        data: None,
        window: None,
        legs: None,
        retention: Retention::keep(incumbent, reason),
    }
    .value()
}

fn refused(plan: &Plan, plan_sha256: &str, reason: &str) -> Value {
    Reply {
        incumbent: plan.incumbent(),
        plan_sha256,
        status: "not_dispatched",
        reason: Some(reason),
        data: Some(plan.data),
        window: None,
        legs: None,
        retention: Retention::keep(plan.incumbent(), reason),
    }
    .value()
}

/// Freeze the roster: the strategy the executor runs now, then the fallbacks
/// in the planner's order and the accepted versions the lane could select. The
/// caller chooses none of it, so a comparison cannot be steered towards one
/// candidate.
pub(crate) fn roster(c: &Config, cfg: &PlannerConfig, data: Data) -> Result<Plan> {
    if !cfg.runs_strategies() {
        return Err("comparison_incumbent_required".into());
    }
    let policy = cfg.strategy_policy()?;
    let library = Library::at(strategy_library::root(c)?);
    let choice = choice::choose(&library, &policy)?;
    let running = choice
        .running
        .as_ref()
        .ok_or("comparison_incumbent_required")?;
    let mut legs = vec![running_leg(&library, running)?];
    let mut seen: Vec<String> = legs.iter().map(|leg| leg.run_id.clone()).collect();
    for name in &policy.fallback {
        if legs.len() == MAX_LEGS {
            break;
        }
        let Some(action) = reference::action(name) else {
            continue;
        };
        let run_id = action.run_id();
        if seen.contains(&run_id) {
            continue;
        }
        seen.push(run_id.clone());
        legs.push(Leg {
            run_id,
            source: action.source.to_vec(),
            params: action.params.clone(),
            top_n: 20,
        });
    }
    for entry in choice.runnable(&library) {
        if legs.len() == MAX_LEGS {
            break;
        }
        if seen.contains(&entry.strategy_id) {
            continue;
        }
        seen.push(entry.strategy_id.clone());
        legs.push(entry_leg(&library, entry)?);
    }
    plan(c, cfg, legs, data)
}

/// A cash plan over `legs`: the sleeve's money, costs and sizing, the
/// planner's exit and risk policies and worker, frozen for `data`.
pub(crate) fn plan(c: &Config, cfg: &PlannerConfig, legs: Vec<Leg>, data: Data) -> Result<Plan> {
    let policy = cfg.strategy_policy()?;
    let costs = c.paper_costs.clone().ok_or("paper_costs_required")?;
    Ok(Plan {
        legs,
        capital: c.sleeves.cash_intraday.capital,
        costs,
        sizing: c.sleeves.cash_intraday.sizing.clone(),
        exit_policy: cfg.exit_policy.clone(),
        risk_policy: c.risk_policy_with_sleeves(cfg),
        execution: c.execution.clone(),
        policy_sha256: policy_sha256(c, &policy.policy_sha256)?,
        worker: cfg.effective_strategy_worker(),
        decision_latency_ms: cfg
            .research_tools
            .as_ref()
            .and_then(|settings| settings.candidate_compute.as_ref())
            .and_then(|compute| compute.strategy.as_ref())
            .and_then(|strategy| strategy.decision_latency_ms),
        from_ms: None,
        to_ms: None,
        data,
    })
}

/// The leg an accepted cash entry runs as.
pub(crate) fn entry_leg(library: &Library, entry: &strategy_library::Entry) -> Result<Leg> {
    Ok(Leg {
        run_id: entry.strategy_id.clone(),
        source: library.source(entry)?,
        params: entry.params.clone(),
        top_n: choice::accepted_top_n(&library.report(entry)?)?,
    })
}

fn running_leg(library: &Library, running: &choice::Running) -> Result<Leg> {
    Ok(Leg {
        run_id: running.run_id(),
        source: running.source(library)?,
        params: running.params().clone(),
        top_n: running.top_n()?,
    })
}

/// Where one batch's kept reports live.
pub(crate) fn root(c: &Config) -> PathBuf {
    c.directory.join("model").join("strategy-comparisons")
}

/// The session's tape, as the book's data identity froze it, and the receipt
/// times it spans. A book with a market archive streams it from there, pushed
/// depth and prepared volumes included; one without reads its own journal.
fn session_tape(
    c: &Config,
    settings: &CandidateStrategySettings,
    plan: &Plan,
    protection: &Protection,
    stop: &dyn Fn() -> Option<&'static str>,
) -> std::result::Result<(Tape, (i64, i64)), String> {
    let limits = settings.tape_limits();
    let data = plan.data;
    if c.market_archive.is_none() {
        let include_previous = !protection.seals(data.previous_session);
        let tape = execution_tape_bounded_with_stop(
            c.quote_source(),
            data.session,
            include_previous.then_some(data.previous_session),
            plan.capital,
            limits,
            data.boundary(include_previous)
                .ok_or("comparison_data_unavailable")?,
            stop,
        )?;
        let range = tape.receipt_range;
        return Ok((Tape::Journal(tape), range));
    }
    let midnight = nivra_core::time::ist_midnight_ms(data.session);
    let open = midnight + i64::from(plan.execution.session_start_minute) * 60_000;
    let close = midnight + i64::from(plan.execution.session_end_minute) * 60_000;
    let range = (open, data.cutoff_ms.min(close));
    if range.0 > range.1 {
        return Err("comparison_window_unavailable".into());
    }
    let window = ArchiveWindow {
        validation_split: None,
        max_days: 1,
        from_session: data.session,
        to_session: data.session,
        from_ms: midnight,
        to_ms: range.1,
        daily: None,
        receipt_id: Some(data.max_receipt_id.ok_or("comparison_data_unavailable")?),
        price_basis: Default::default(),
    };
    let (tape, _) = archive_window_tape(
        c,
        &window,
        plan.capital,
        limits,
        settings.replay_universe_size,
    )
    .map_err(|error| error.code().to_owned())?;
    Ok((
        Tape::Archive(tape.ok_or("strategy_replay_quotes_unavailable")?),
        range,
    ))
}

/// Run one frozen plan over the session's own tape and answer with every leg's
/// outcome in one record. Admission comes before the tape is read: the dates the
/// caller named and the sessions this book's tape can hold are checked while
/// nothing has been read, and the measured window is checked again afterwards.
pub(crate) fn run(
    c: &Config,
    settings: &CandidateStrategySettings,
    plan: &Plan,
    plan_sha256: &str,
    preempted: &dyn Fn() -> bool,
    _slot: &crate::lock::AdvisoryLock,
) -> Result<Value> {
    if plan.capital <= Amount::ZERO {
        return Ok(refused(plan, plan_sha256, "cash_sleeve_capital_required"));
    }
    // The slot is the book's one serialized authority over qualification: the
    // confirmation pass takes it before it opens and spends a reserved window,
    // so no reservation can be committed while this reads. Both stores are read
    // here, after the slot and before any tape.
    let protection = Protection::load(c)?;
    if let Some(reason) = protection
        .refuses_named(plan.from_ms, plan.to_ms)
        .or_else(|| protection.refuses_sessions(plan.data))
    {
        return Ok(refused(plan, plan_sha256, reason));
    }
    let stop = wall_stop(settings, preempted);
    let Passed {
        window,
        receipt_range,
        outcomes,
    } = match pass_session(c, settings, plan, &protection, &stop)? {
        Ok(passed) => passed,
        Err(reason) => return Ok(refused(plan, plan_sha256, &reason)),
    };
    let retention = if (window.from_ms, window.to_ms) != receipt_range {
        Retention::keep(plan.incumbent(), "comparison_window_narrowed")
    } else {
        retention(plan, &outcomes)
    };
    let legs: Vec<Value> = outcomes
        .iter()
        .map(|(run_id, outcome)| match outcome {
            LegOutcome::Report { sha256, report } => json!({
                "run_id":run_id,
                "status":"reported",
                "report_sha256":sha256,
                "net_with_open_marks":net_with_open_marks(report),
                "summary":report["summary"],
                "tape":report["tape"],
                "strategy_failures":report["strategy_failures"],
            }),
            LegOutcome::Refused(reason) => json!({
                "run_id":run_id,"status":"refused","reason":reason
            }),
        })
        .collect();
    Ok(Reply {
        incumbent: plan.incumbent(),
        plan_sha256,
        status: "completed",
        reason: None,
        data: Some(plan.data),
        window: Some(window),
        legs: Some(legs),
        retention,
    }
    .value())
}

pub(crate) type Outcomes = Vec<(String, LegOutcome)>;

/// What one pass over the session's tape produced.
pub(crate) struct Passed {
    pub window: Window,
    /// The receipt times the tape spans.
    pub receipt_range: (i64, i64),
    pub outcomes: Outcomes,
}

/// A stop for one pass: preemption, else the replay's wall budget.
pub(crate) fn wall_stop<'a>(
    settings: &CandidateStrategySettings,
    preempted: &'a dyn Fn() -> bool,
) -> impl Fn() -> Option<&'static str> + 'a {
    let started = Instant::now();
    let budget = Duration::from_millis(settings.max_wall_ms);
    move || {
        if preempted() {
            Some("strategy_replay_preempted")
        } else if started.elapsed() >= budget {
            Some("strategy_replay_wall_budget")
        } else {
            None
        }
    }
}

/// Desk replays use the scoreboard tape and a frozen starting portfolio.
pub(crate) fn grade_pair(
    c: &Config,
    settings: &CandidateStrategySettings,
    plan: &Plan,
    opening: &nivra_core::execution::Portfolio,
    stop: &dyn Fn() -> Option<&'static str>,
) -> Result<[Amount; 2]> {
    let (tape, range) = session_tape(c, settings, plan, &Protection::default(), stop)?;
    let window = measure(range, plan)?;
    replay::grade_pair(
        plan,
        &window,
        tape.manifest(),
        tape.events()?,
        opening,
        stop,
    )
}

/// Read the plan's session tape and run every leg over it in one pass. The
/// measured window must clear `protection` before any leg runs. The error is
/// the code that stopped the pass before any leg reported.
pub(crate) fn pass_session(
    c: &Config,
    settings: &CandidateStrategySettings,
    plan: &Plan,
    protection: &Protection,
    stop: &dyn Fn() -> Option<&'static str>,
) -> Result<std::result::Result<Passed, String>> {
    let (tape, receipt_range) = match session_tape(c, settings, plan, protection, stop) {
        Ok(tape) => tape,
        Err(reason) => return Ok(Err(reason)),
    };
    let window = match measure(receipt_range, plan) {
        Ok(window) => window,
        Err(reason) => return Ok(Err(reason.into())),
    };
    if let Some(reason) = protection.refuses_cover(&window) {
        return Ok(Err(reason.into()));
    }
    let mut manifest: Value = serde_json::from_slice(tape.manifest())?;
    manifest["execution"] = json!(plan.execution);
    Ok(pass(
        plan,
        &window,
        &serde_json::to_vec(&manifest)?,
        tape.events()?,
        &root(c),
        stop,
    )?
    .map(|outcomes| Passed {
        window,
        receipt_range,
        outcomes,
    })
    .map_err(str::to_owned))
}

/// The pass itself, over one tape. Every leg keeps its own book, worker and
/// counters, so a refused leg leaves its siblings untouched.
fn pass(
    plan: &Plan,
    window: &Window,
    manifest: &[u8],
    events: replay::EventSource<'_>,
    directory: &std::path::Path,
    stop: &dyn Fn() -> Option<&'static str>,
) -> Result<std::result::Result<Outcomes, &'static str>> {
    let mut candidates: Vec<replay::Candidate<'_>> = plan
        .legs
        .iter()
        .map(|leg| replay::Candidate {
            source: &leg.source,
            parameters: plan.parameters(leg, window),
        })
        .collect();
    let compared = replay::run_candidates(&plan.worker, &mut candidates, manifest, events, stop)?;
    if let Some(stopped) = compared.stopped {
        return Ok(Err(stopped.reason));
    }
    let mut outcomes = Vec::with_capacity(plan.legs.len());
    for (leg, outcome) in plan.legs.iter().zip(compared.outcomes) {
        outcomes.push((
            leg.run_id.clone(),
            match outcome {
                replay::CandidateOutcome::Report(report) => {
                    // Kept by content hash, so a reviewer reads the exact report
                    // a leg produced without any file grading it.
                    std::fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o700)
                        .create(directory)?;
                    let bytes = crate::canonical_json::bytes(&report)?;
                    let sha256 = digest(&bytes);
                    strategy_library::write_new(directory, &format!("{sha256}.json"), &bytes)?;
                    LegOutcome::Report { sha256, report }
                }
                replay::CandidateOutcome::Failed(reason) => LegOutcome::Refused(reason),
            },
        ));
    }
    Ok(Ok(outcomes))
}

fn measure(receipts: (i64, i64), plan: &Plan) -> std::result::Result<Window, &'static str> {
    let from_ms = plan.from_ms.unwrap_or(receipts.0).max(receipts.0);
    let to_ms = plan.to_ms.unwrap_or(receipts.1).min(receipts.1);
    if from_ms > to_ms {
        return Err("comparison_window_unavailable");
    }
    Ok(Window {
        from_day: nivra_core::time::ist_date_opt(from_ms).ok_or("strategy_replay_clock_invalid")?,
        to_day: nivra_core::time::ist_date_opt(to_ms).ok_or("strategy_replay_clock_invalid")?,
        from_ms,
        to_ms,
    })
}
