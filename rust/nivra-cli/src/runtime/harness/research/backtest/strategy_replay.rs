use super::*;
use crate::runtime::paper_replay::{
    ArchiveTape, ArchiveTapeError, ArchiveWindow, ArchiveWindowReport, ExecutionTape, TapeBoundary,
    TapeLimits, archive_window_tape, execution_tape_bounded_with_stop,
};
use crate::runtime::strategy::{self, replay};
use crate::runtime::strategy_library::{self, Author, Library, acceptance, review};
use std::os::unix::fs::DirBuilderExt;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

/// Host-owned checks for a frozen autonomous replay and its action comparator.
pub(crate) struct ReplayGate<'a> {
    pub sessions: &'a [chrono::NaiveDate],
    pub parent: Option<(&'a [u8], &'a Value)>,
    pub max_drawdown_bps: i64,
    pub sizing: &'a nivra_core::sleeve::SizingPolicy,
    pub exit_policy: &'a Option<nivra_core::execution::ExitPolicy>,
    pub risk_policy: &'a Option<nivra_core::risk::RiskPolicy>,
    pub worker: &'a strategy::WorkerConfig,
    pub slot: &'a AdvisoryLock,
    pub parity: Option<replay::TranslationParity>,
}

/// `backtest` over a quote tape: replay the source as a
/// `strategy_actions_v1` strategy over a frozen quote tape with the book's
/// capital, costs and exit policy. The
/// report is kept by content hash under `model/strategy-replays/`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn strategy_backtest(
    c: &Config,
    cfg: &PlannerConfig,
    candidate: &CandidateComputeSettings,
    author: Author,
    args: &BacktestArgs,
    now: i64,
    preempted: &dyn Fn() -> bool,
    mut gate: Option<ReplayGate<'_>>,
    held: Option<&AdvisoryLock>,
) -> Result<Value> {
    let started = Instant::now();
    let Some(settings) = candidate.strategy.as_ref().filter(|s| s.enabled) else {
        return Ok(not_dispatched("candidate_strategy_disabled"));
    };
    settings.validate()?;
    let dataset = candidate
        .datasets
        .iter()
        .find(|d| d.dataset_id == args.dataset_id);
    let bounds = if let Some(gate) = &gate {
        gate.sessions
            .first()
            .zip(gate.sessions.last())
            .map(|(&from, &to)| (from, to))
    } else {
        match dataset.map(|d| &d.kind) {
            None if args.dataset_id == RECENT_ARCHIVE_DATASET_ID => {
                if args.selection_to_ms > now {
                    return Ok(not_dispatched("candidate_archive_window_in_future"));
                }
                let recent = match RecentArchiveWindow::resolve(
                    c,
                    settings,
                    args.selection_to_ms.saturating_add(1).min(now),
                ) {
                    Ok(recent) => recent,
                    Err(reason) => return Ok(not_dispatched(reason)),
                };
                if args.selection_from_ms < recent.selection_from_ms
                    || args.selection_to_ms > recent.selection_to_ms
                {
                    return Ok(not_dispatched(
                        "candidate_recent_archive_selection_outside_window",
                    ));
                }
                Some(recent.session_bounds())
            }
            Some(CandidateDatasetKind::ArchiveWindow {
                from_session,
                to_session,
            }) => Some((*from_session, *to_session)),
            Some(CandidateDatasetKind::CurrentSessionFeatures)
                if args.archive_daily_window.is_none() && args.as_of_receipt_id.is_none() =>
            {
                None
            }
            _ => return Ok(not_dispatched("candidate_strategy_dataset_unsupported")),
        }
    };
    if bounds.is_some() && args.selection_to_ms > now {
        return Ok(not_dispatched("candidate_archive_window_in_future"));
    }
    // A gate holds the slot itself; a queued replay arrives with it held; a
    // direct call takes the slot for its own run.
    let owned_slot = match (gate.is_none(), held) {
        (true, None) => super::super::compute_slot(c)?,
        _ => None,
    };
    let Some(_slot) = gate
        .as_ref()
        .map(|g| g.slot)
        .or(held)
        .or(owned_slot.as_ref())
    else {
        return Ok(not_dispatched("research_compute_busy"));
    };
    if gate.is_none()
        && crate::runtime::autoresearch::enabled(cfg).is_some()
        && let Some((from, to)) = bounds
    {
        let mut store = crate::runtime::autoresearch::open(c)?;
        if store.holdout_overlaps(from, to)? {
            return Ok(not_dispatched("research_holdout_sealed"));
        }
        store.record_replay_exposure(from, to)?;
    }
    let window = bounds.map(|(from_session, to_session)| ArchiveWindow {
        max_days: settings.max_archive_window_days,
        from_session,
        to_session,
        from_ms: args.selection_from_ms,
        to_ms: args.selection_to_ms,
        daily: args.archive_daily_window,
        receipt_id: args.as_of_receipt_id,
        price_basis: Default::default(),
    });
    let Some(costs) = c.paper_costs.clone() else {
        return Ok(not_dispatched("paper_costs_required"));
    };
    // A strategy trades the cash sleeve, so it replays with that sleeve's
    // capital and policy.
    let capital = c.sleeves.cash.capital;
    if capital <= nivra_core::finance::Amount::ZERO {
        return Ok(not_dispatched("cash_sleeve_capital_required"));
    }
    let budget = Duration::from_millis(settings.max_wall_ms);
    let stop = || {
        if preempted() {
            Some("strategy_replay_preempted")
        } else if started.elapsed() >= budget {
            Some("strategy_replay_wall_budget")
        } else {
            None
        }
    };
    let limits = TapeLimits {
        max_quote_events: settings.max_quote_events,
        max_observations: settings.max_observations,
        max_tape_bytes: settings.max_tape_bytes,
    };
    let (tape, archive) = match build_tape(
        c.clone(),
        window,
        capital,
        limits,
        settings.replay_universe_size,
        now,
        &stop,
    ) {
        Ok(result) => result,
        Err(TapeBuild::Failed(reason))
            if matches!(
                reason.as_str(),
                "strategy_replay_preempted" | "strategy_replay_wall_budget"
            ) =>
        {
            return Ok(stopped_replay(&reason, 0, None));
        }
        Err(TapeBuild::Failed(reason)) => return Ok(not_dispatched(&reason)),
        Err(TapeBuild::TooLarge(refusal)) => {
            return Ok(json!({
                "status":"not_dispatched",
                "reason":refusal.code,
                "tape":refusal.answer(),
                "next_condition":"narrow_the_selection_window_or_lower_replay_universe_size"
            }));
        }
    };
    let Some(tape) = tape else {
        return Ok(json!({
            "status":"not_dispatched",
            "reason":"strategy_replay_quotes_unavailable",
            "tape":{"archive_window":archive}
        }));
    };
    let parameters = replay::Parameters {
        version: 1,
        capital: Some(capital),
        costs: Some(costs),
        sizing: Some(
            gate.as_ref()
                .map_or_else(|| c.sleeves.cash.policy(), |g| g.sizing.clone()),
        ),
        exit_policy: gate
            .as_ref()
            .map_or_else(|| cfg.exit_policy.clone(), |g| g.exit_policy.clone()),
        risk_policy: gate
            .as_ref()
            .map_or_else(|| cfg.risk.clone(), |g| g.risk_policy.clone()),
        params: args.params.clone(),
        top_n: 20,
        decision_latency_ms: settings.decision_latency_ms,
        from_ms: Some(args.selection_from_ms),
        to_ms: Some(args.selection_to_ms),
    };
    let worker = gate
        .as_ref()
        .map_or_else(|| cfg.effective_strategy_worker(), |g| g.worker.clone());
    if let Err(reasons) = review::static_check(
        &worker.python_path,
        args.source.as_bytes(),
        worker.env_dir.is_some(),
    ) {
        return Ok(json!({
            "status": "not_dispatched",
            "reason": "strategy_review_unsafe",
            "reasons": reasons,
        }));
    }
    // The tape's covered sessions, not the strategy's calls, cut the window:
    // the same strategy gets the same held-out dates whatever it does, and a
    // date the tape never reaches cannot be held out or graded.
    let sessions: Vec<chrono::NaiveDate> = archive.as_ref().map_or_else(
        || vec![c.session],
        |info| {
            info.sessions
                .iter()
                .copied()
                .filter(|day| !info.missing_sessions.contains(day))
                .collect()
        },
    );
    let split = acceptance::split(&sessions, args.selection_from_ms, args.selection_to_ms);
    let source_sha256 = digest(args.source.as_bytes());
    let strategy_id = strategy_library::strategy_id(&source_sha256, &args.params)?;
    // One held-out date grades one strategy. The same source and params may be
    // replayed to reproduce a verdict; a different candidate over dates that
    // were already scored is refused before it can be tuned against them.
    if let Some(split) = &split {
        let library = Library::at(strategy_library::root(c)?);
        if let Some(spent) = library.holdout_use(&split.holdout.sessions, &strategy_id)? {
            return Ok(json!({
                "status":"not_dispatched",
                "reason":"strategy_holdout_consumed",
                "holdout":split.holdout,
                "consumed":spent,
                "next_condition":"wait_for_a_later_closed_session"
            }));
        }
    }
    let segment = SegmentRun {
        worker: &worker,
        source: args.source.as_bytes(),
        manifest: tape.manifest(),
        stop: &stop,
    };
    let windowed = |segment: &acceptance::Segment| replay::Parameters {
        from_ms: Some(segment.from_ms),
        to_ms: Some(segment.to_ms),
        ..parameters.clone()
    };
    // The parent comparator shares the candidate's graded pass: one read of the
    // tape, and both strategies finish together, so the comparison is atomic.
    let parent = gate.as_ref().and_then(|gate| gate.parent);
    let parent_report;
    let (mut report, in_sample) = match &split {
        Some(split) => {
            let in_sample = match pass(&segment, &windowed(&split.in_sample), &tape, None) {
                Pass::Report(report) => report,
                Pass::Answer(answer) => return Ok(answer),
            };
            let compared = match compared_pass(
                &segment,
                &windowed(&split.holdout),
                parent,
                &tape,
                gate.as_mut().and_then(|g| g.parity.as_mut()),
            ) {
                Pass::Report(compared) => compared,
                Pass::Answer(answer) => return Ok(answer),
            };
            parent_report = compared.parent;
            (compared.candidate, Some(in_sample))
        }
        None => {
            let compared = match compared_pass(
                &segment,
                &parameters,
                parent,
                &tape,
                gate.as_mut().and_then(|g| g.parity.as_mut()),
            ) {
                Pass::Report(compared) => compared,
                Pass::Answer(answer) => return Ok(answer),
            };
            parent_report = compared.parent;
            (compared.candidate, None)
        }
    };
    let qualification = if let Some(gate) = &gate {
        let summary = &report["summary"];
        let net: Amount = serde_json::from_value(summary["net_pnl"].clone())?;
        let worst: Amount = serde_json::from_value(summary["worst_drawdown"].clone())?;
        let drawdown = worst
            .checked_mul(Amount::from_integer(10_000))?
            .checked_floor_ratio(capital)?;
        // Each segment must call the strategy on every session it claims.
        let covered = |report: &Value, expected: &Value| report["tape"]["dates"] == *expected;
        let complete = archive
            .as_ref()
            .is_none_or(|info| info.missing_sessions.is_empty())
            && match (&split, &in_sample) {
                (Some(split), Some(in_sample)) => {
                    covered(in_sample, &json!(split.in_sample.sessions))
                        && covered(&report, &json!(split.holdout.sessions))
                }
                _ => covered(&report, &json!(gate.sessions)),
            };
        let flat = summary["open_positions"] == 0
            && in_sample
                .as_ref()
                .is_none_or(|run| run["summary"]["open_positions"] == 0);
        let mut reason = if !complete {
            Some("quote_coverage_incomplete")
        } else if !flat {
            Some("quote_positions_open")
        } else if net <= Amount::ZERO {
            Some("quote_net_not_positive")
        } else if drawdown > i128::from(gate.max_drawdown_bps) {
            Some("drawdown_exceeded")
        } else {
            None
        };
        if let Some(parity) = &gate.parity {
            let (failure, evidence) = parity.verdict();
            report["translation_parity"] = evidence;
            if let Some(failure) = failure {
                reason.get_or_insert(failure);
            }
        }
        // The parent is compared on the same held-out dates as the candidate,
        // from the report the shared pass already produced.
        let comparator = if gate.parent.is_some() {
            match parent_report
                .as_ref()
                .filter(|_| complete)
                .filter(|baseline| baseline["tape"]["dates"] == report["tape"]["dates"])
                .filter(|baseline| baseline["summary"]["open_positions"] == 0)
            {
                Some(baseline) => Some(serde_json::from_value::<Amount>(
                    baseline["summary"]["net_pnl"].clone(),
                )?),
                None => {
                    reason.get_or_insert("quote_parent_evidence_unavailable");
                    None
                }
            }
        } else {
            Some(Amount::ZERO)
        };
        let delta = comparator.map(|pnl| net.checked_sub(pnl)).transpose()?;
        if delta.is_some_and(|delta| delta <= Amount::ZERO) {
            reason.get_or_insert("quote_parent_not_improved");
        }
        report["qualification"] = json!({"comparator_net_pnl":comparator,"paired_net_pnl":delta,
            "complete":complete,"reason":reason,
            "in_sample_net_pnl":in_sample.as_ref().map(|run| run["summary"]["net_pnl"].clone())});
        reason
    } else {
        None
    };
    let directory = c.directory.join("model").join("strategy-replays");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)?;
    if let (Some(split), Some(in_sample)) = (&split, &in_sample) {
        // The in-sample run is kept beside the grade, so a reviewer can read
        // both parts of the window and check the split.
        let in_sample_bytes = nivra_cli::canonical_json::bytes(in_sample)?;
        let in_sample_sha256 = digest(&in_sample_bytes);
        strategy_library::write_new(
            &directory,
            &format!("{in_sample_sha256}.json"),
            &in_sample_bytes,
        )?;
        report = split_report(report, in_sample, split, &in_sample_sha256)?;
    }
    if let Some(archive) = archive {
        report["tape"]["archive_window"] = json!(archive);
        report["tape"]["events_sha256"] = report["events_sha256"].clone();
    }
    let bytes = nivra_cli::canonical_json::bytes(&report)?;
    let report_sha256 = digest(&bytes);
    // Content-addressed: an existing file already holds these exact bytes.
    let name = format!("{report_sha256}.json");
    strategy_library::write_new(&directory, &name, &bytes)?;
    // Acceptance reads the stored bytes, so a damaged file cannot register.
    let stored = crate::read_bounded(&directory.join(&name), 32 * 1024 * 1024)
        .map_err(|_| "strategy_replay_report_unreadable")?;
    let thresholds_used = cfg.strategy_acceptance.clone().unwrap_or_default();
    // A gate reason is final; otherwise the stored report is graded against the
    // thresholds on its held-out part.
    let graded: std::result::Result<acceptance::Accepted, Value> = match qualification {
        Some(reason) => Err(json!({"verdict":"rejected","reasons":[reason]})),
        None => match acceptance::accept(
            &stored,
            &report_sha256,
            args.source.as_bytes(),
            &thresholds_used,
        ) {
            Ok(accepted) => Ok(accepted),
            Err(refused) => Err(json!({"verdict":"rejected","reasons":refused.reasons,
                "thresholds":thresholds_used,"figures":refused.figures})),
        },
    };
    // Every completed replay spends the held-out dates it was graded on,
    // whatever the verdict, so a refused candidate cannot be tuned against
    // them and resubmitted. A failed write refuses the whole replay: nothing
    // registers on a ledger the host could not record.
    if let Some(split) = &split {
        Library::at(strategy_library::root(c)?)
            .record_holdout(strategy_library::HoldoutUse {
                strategy_id,
                source_sha256,
                report_sha256: report_sha256.clone(),
                sessions: split.holdout.sessions.clone(),
                from_ms: split.holdout.from_ms,
                to_ms: split.holdout.to_ms,
                verdict: if graded.is_ok() {
                    "accepted"
                } else {
                    "rejected"
                }
                .into(),
                at_ms: now,
            })
            .map_err(|_| "strategy_holdout_unrecorded")?;
    }
    let acceptance = match graded {
        Ok(accepted) => register_accepted(c, cfg, &accepted, author, now),
        Err(refusal) => refusal,
    };
    Ok(json!({
        "status":"completed",
        "abi":strategy::ABI,
        "evidence":"quote_tape",
        "task_key":args.task_key,
        "hypothesis":args.hypothesis,
        "report_sha256":report_sha256,
        "source_sha256":report["source_sha256"],
        "env_sha256":report["worker"]["env_sha256"],
        "summary":report["summary"],
        "tape":report["tape"],
        "holdout":report["holdout"],
        "in_sample":report["in_sample"],
        "action_outcomes":report["action_outcomes"],
        "strategy_failures":report["strategy_failures"],
        "trades":report["trades"].as_array().map(|t| t.iter().take(50).collect::<Vec<_>>()),
        "acceptance":acceptance,
        "paper_only":true
    }))
}

/// The kept report is the held-out run, with the in-sample run's summary, tape
/// block, failures and report hash beside it. Acceptance reads the held-out
/// figures from this report and recounts them from its fill ledger.
pub(crate) fn split_report(
    mut report: Value,
    in_sample: &Value,
    split: &acceptance::Split,
    in_sample_sha256: &str,
) -> Result<Value> {
    let fills = report["fills"]
        .as_array()
        .ok_or("strategy_replay_fill_ledger_missing")?;
    let held = acceptance::derived(fills).map_err(|_| "strategy_replay_fill_invalid")?;
    report["holdout"] = json!({
        "rule": acceptance::HOLDOUT_RULE,
        "sessions": split.holdout.sessions,
        "from_ms": split.holdout.from_ms,
        "to_ms": split.holdout.to_ms,
        "round_trips": held.round_trips,
        "active_dates": held.active_dates,
    });
    report["in_sample"] = json!({
        "sessions": split.in_sample.sessions,
        "from_ms": split.in_sample.from_ms,
        "to_ms": split.in_sample.to_ms,
        "report_sha256": in_sample_sha256,
        "summary": in_sample["summary"],
        "tape": in_sample["tape"],
        "strategy_failures": in_sample["strategy_failures"],
    });
    Ok(report)
}

fn stopped_replay(reason: &str, strategy_calls: usize, last_at_ms: Option<i64>) -> Value {
    json!({
        "status":"not_dispatched",
        "reason":reason,
        "strategy_calls":strategy_calls,
        "last_at_ms":last_at_ms,
        "next_condition":"retry_with_a_narrower_selection_window"
    })
}

/// A pass that produced a result, or the answer `backtest` gives instead of one
/// when it stopped on budget or could not read its tape.
enum Pass<T> {
    Report(T),
    Answer(Value),
}

fn pass(
    segment: &SegmentRun<'_>,
    parameters: &replay::Parameters,
    tape: &Tape,
    parity: Option<&mut replay::TranslationParity>,
) -> Pass<Value> {
    match segment.replay(parameters, tape, parity) {
        Ok(Ok(report)) => Pass::Report(report),
        // No report is kept for a partial replay.
        Ok(Err(stopped)) => Pass::Answer(stopped_replay(
            stopped.reason,
            stopped.strategy_calls,
            stopped.last_at_ms,
        )),
        Err(error) => Pass::Answer(not_dispatched(&crate::runtime::failure_code(
            error.as_ref(),
        ))),
    }
}

/// One read of the tape that graded the candidate and, when the gate names one,
/// its parent comparator.
struct ComparedPass {
    candidate: Value,
    parent: Option<Value>,
}

fn compared_pass(
    segment: &SegmentRun<'_>,
    parameters: &replay::Parameters,
    parent: Option<(&[u8], &Value)>,
    tape: &Tape,
    parity: Option<&mut replay::TranslationParity>,
) -> Pass<ComparedPass> {
    match segment.compare(parameters, parent, tape, parity) {
        Ok(Ok(compared)) => Pass::Report(compared),
        Ok(Err(stopped)) => Pass::Answer(stopped_replay(
            stopped.reason,
            stopped.strategy_calls,
            stopped.last_at_ms,
        )),
        Err(error) => Pass::Answer(not_dispatched(&crate::runtime::failure_code(
            error.as_ref(),
        ))),
    }
}

/// One replay pass over a tape: a whole window, or one part of a split window.
/// Each pass starts with the sleeve's capital and an empty portfolio, so the
/// held-out part cannot inherit an in-sample position.
struct SegmentRun<'a> {
    worker: &'a strategy::WorkerConfig,
    source: &'a [u8],
    manifest: &'a [u8],
    stop: &'a dyn Fn() -> Option<&'static str>,
}

impl SegmentRun<'_> {
    fn replay(
        &self,
        parameters: &replay::Parameters,
        tape: &Tape,
        parity: Option<&mut replay::TranslationParity>,
    ) -> Result<std::result::Result<Value, replay::Stopped>> {
        replay::run_with_parity(
            self.worker,
            self.source,
            parameters,
            self.manifest,
            tape.events()?,
            self.stop,
            parity,
        )
    }

    /// Grade the candidate and, when the gate names one, its parent comparator
    /// over one read of the tape. Both start from the sleeve's capital and an
    /// empty book, so neither inherits the other's positions.
    fn compare(
        &self,
        parameters: &replay::Parameters,
        parent: Option<(&[u8], &Value)>,
        tape: &Tape,
        parity: Option<&mut replay::TranslationParity>,
    ) -> Result<std::result::Result<ComparedPass, replay::Stopped>> {
        let mut candidates: Vec<replay::Candidate<'_>> = Vec::with_capacity(2);
        candidates.push(replay::Candidate {
            source: self.source,
            parameters: parameters.clone(),
            parity,
        });
        if let Some((source, params)) = parent {
            candidates.push(replay::Candidate {
                source,
                parameters: replay::Parameters {
                    params: params.clone(),
                    ..parameters.clone()
                },
                parity: None,
            });
        }
        let compared = replay::run_candidates(
            self.worker,
            &mut candidates,
            self.manifest,
            tape.events()?,
            self.stop,
        )?;
        if let Some(stopped) = compared.stopped {
            return Ok(Err(stopped));
        }
        let mut outcomes = compared.outcomes.into_iter();
        let candidate = match outcomes.next() {
            Some(replay::CandidateOutcome::Report(report)) => report,
            Some(replay::CandidateOutcome::Failed(reason)) => return Err(reason.into()),
            None => return Err("strategy_replay_candidate_missing".into()),
        };
        // A parent that refused or failed is missing evidence, not an error in
        // the candidate's own grade.
        let parent = match outcomes.next() {
            Some(replay::CandidateOutcome::Report(report)) => Some(report),
            _ => None,
        };
        Ok(Ok(ComparedPass { candidate, parent }))
    }
}

/// What a replay runs over: a book journal's in-memory tape, or an archive
/// window streamed from a database cursor.
enum Tape {
    Journal(ExecutionTape),
    Archive(ArchiveTape),
}

impl Tape {
    fn manifest(&self) -> &[u8] {
        match self {
            Tape::Journal(tape) => &tape.manifest,
            Tape::Archive(tape) => &tape.manifest,
        }
    }

    /// A fresh pass over the events; the gate replays the parent on another.
    fn events(&self) -> Result<replay::EventSource<'_>> {
        Ok(match self {
            Tape::Journal(tape) => replay::EventSource::journal(&tape.events),
            Tape::Archive(tape) => replay::EventSource::archive(tape.events()?),
        })
    }
}

type BuiltTape = (Option<Tape>, Option<ArchiveWindowReport>);

/// A tape the builder could not hand to a replay: a failure code, or a bound
/// that refused the measured tape with its numbers.
enum TapeBuild {
    Failed(String),
    TooLarge(Box<crate::runtime::paper_replay::TapeRefusal>),
}

fn build_tape(
    c: Config,
    window: Option<ArchiveWindow>,
    capital: Amount,
    limits: TapeLimits,
    universe_size: usize,
    now: i64,
    stop: &dyn Fn() -> Option<&'static str>,
) -> std::result::Result<BuiltTape, TapeBuild> {
    if let Some(reason) = stop() {
        return Err(TapeBuild::Failed(reason.into()));
    }
    // A synchronous archive query can be waiting on I/O while a decision
    // turn arrives. Release the lane promptly and let only the in-flight
    // operation finish under the archive connection's timeouts.
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = cancel.clone();
    let (send, receive) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("strategy-tape".into())
        .spawn(move || {
            let stop = || {
                worker_cancel
                    .load(Ordering::Relaxed)
                    .then_some("strategy_replay_cancelled")
            };
            let result = match window {
                Some(window) => archive_window_tape(&c, &window, capital, limits, universe_size)
                    .map(|(tape, archive)| (tape.map(Tape::Archive), Some(archive)))
                    .map_err(|error| match error {
                        ArchiveTapeError::Failed(code) => TapeBuild::Failed(code),
                        ArchiveTapeError::OverLimit(refusal) => TapeBuild::TooLarge(refusal),
                    }),
                None => execution_tape_bounded_with_stop(
                    c.quote_source(),
                    c.session,
                    previous_trading_session(&c),
                    capital,
                    limits,
                    TapeBoundary::wall_clock(now),
                    &stop,
                )
                .map(|tape| (Some(Tape::Journal(tape)), None))
                .map_err(TapeBuild::Failed),
            };
            let _ = send.send(result);
        })
        .map_err(|_| TapeBuild::Failed("strategy_replay_tape_worker_failed".into()))?;
    loop {
        if let Some(reason) = stop() {
            cancel.store(true, Ordering::Relaxed);
            return Err(TapeBuild::Failed(reason.into()));
        }
        match receive.recv_timeout(Duration::from_millis(10)) {
            Ok(result) => {
                return stop().map_or(result, |reason| Err(TapeBuild::Failed(reason.into())));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(TapeBuild::Failed(
                    "strategy_replay_tape_worker_failed".into(),
                ));
            }
        }
    }
}

/// Review gate (AST + model review) and registration for a report that already
/// passed acceptance. The verdict goes back to the model; failures are
/// reported, never hidden.
fn register_accepted(
    c: &Config,
    cfg: &PlannerConfig,
    accepted: &acceptance::Accepted<'_>,
    author: Author,
    now: i64,
) -> Value {
    let thresholds = accepted.thresholds.clone();
    let library = match strategy_library::root(c).map(Library::at) {
        Ok(library) => library,
        Err(error) => {
            return json!({
                "verdict": "accepted",
                "registration": "failed",
                "reason": crate::runtime::failure_code(error.as_ref()),
                "thresholds": thresholds,
            });
        }
    };
    let worker = cfg.effective_strategy_worker();
    let cached = library.cached_review(&accepted.source_sha256);
    let entry_review = if let Some(cached) = cached {
        cached
    } else {
        let (Some(agent_settings), Some(target)) =
            (cfg.agent.as_ref(), cfg.strategy_review_target())
        else {
            return json!({
                "verdict": "accepted",
                "registration": "failed",
                "reason": "strategy_review_model_unavailable",
                "thresholds": thresholds,
            });
        };
        let mut reviewer = review::PiModelReviewer {
            settings: agent_settings,
            target: &target,
            request_id: format!("review-{}-{now}", &accepted.source_sha256[..12]),
            source_sha256: accepted.source_sha256.clone(),
        };
        match review::review_source(
            &worker.python_path,
            accepted.source,
            worker.env_dir.is_some(),
            None,
            &mut reviewer,
            now,
        ) {
            Ok(review) => review,
            Err(reasons) => {
                return json!({
                    "verdict": "accepted",
                    "registration": "failed",
                    "reason": "strategy_review_unsafe",
                    "review_reasons": reasons,
                    "thresholds": thresholds,
                });
            }
        }
    };
    match library.register(accepted, &entry_review, author, now) {
        Ok(registration) => json!({
            "verdict":"accepted",
            "strategy_id":registration.entry.strategy_id,
            "registration":registration.status,
            "review_model":entry_review.model,
            "thresholds":thresholds
        }),
        Err(error) => json!({
            "verdict":"accepted",
            "registration":"failed",
            "reason":crate::runtime::failure_code(error.as_ref()),
            "thresholds":thresholds
        }),
    }
}
