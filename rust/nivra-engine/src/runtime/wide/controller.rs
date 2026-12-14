//! Dated paper loop and worker orchestration; financial helpers remain in wide.
use super::reads::ReadOutcome;
use super::*;
use crate::runtime::{
    controller_events::{Event as ControllerEvent, Events, Inbox, Notify},
    market_archive::capture,
    systemd::LoopNotify,
};
pub(super) use nivra_core::book::SleeveId;
use std::sync::atomic::{AtomicBool, Ordering};

pub(in crate::runtime) mod bench;
pub(crate) mod choice_watch;
mod close;
mod dispatch;
mod health;
mod intraday_restore;
pub(in crate::runtime) mod latency;
mod option_inputs;
mod prepare;
pub(super) mod quotes;
pub(in crate::runtime) mod rank_worker;
pub(in crate::runtime) mod sleeves;
mod strategy_inputs;
mod trading;
pub(in crate::runtime) mod view;

/// Explicit research-context availability, independent of the research worker
/// status. A missing session end is reported as unavailable, never replaced by
/// a fabricated cutoff or by an idle research tick.
pub(crate) fn research_context_status(unavailable: bool) -> serde_json::Value {
    if unavailable {
        serde_json::json!({
            "status":"unavailable",
            "reason":"controller_session_end_unavailable",
            "action":"none"
        })
    } else {
        serde_json::json!({"status":"available"})
    }
}

pub(in crate::runtime) fn run(c: &Config) -> Result<()> {
    let mut controller = Controller::start(c)?;
    controller.note_session("startup");
    // The book is open and every worker is up: the unit may be admitted. From
    // here each finished pass proves the loop is not stuck.
    let mut notify = LoopNotify::start();
    notify.ready();
    notify.pass();
    let mut events = Events::default();
    loop {
        match controller.tick(&events) {
            Ok(Flow::Continue) => {}
            Ok(Flow::Stopped { at }) => return controller.stop(at),
            Err(error) => {
                controller.stop_archive()?;
                return Err(error);
            }
        }
        notify.pass();
        // Poll at least once per ping even when the next deadline is hours
        // away, so an idle controller still reports that it is alive. A pass
        // that never returns sends no ping, which is what expires the unit's
        // watchdog instead of leaving open positions unguarded.
        let due = notify.idle_wait(controller.time_until_due());
        events = controller.events.wait(due);
    }
}

const HISTORY_CANCEL_WAIT: Duration = Duration::from_secs(5);

/// How long a failed archive coverage read waits before it is tried again.
const COVERAGE_RETRY_MS: i64 = 60_000;

/// Least time between two scanner checkpoints. The scanner is rebuilt from the
/// feed and the REST walk, so a restart that loses its last half minute only
/// re-reads it; a graceful stop always writes it. The rank worker writes it
/// from the scanner copy a rank request already carries.
pub(super) const SCANNER_CHECKPOINT_MS: i64 = 30_000;

/// Least time between two book mark checkpoints when only marks moved. A fill,
/// exit, halt or any other ledger change is written before the pass moves on.
pub(super) const MARK_CHECKPOINT_MS: i64 = 30_000;

/// How long a degraded archive waits before it tries to open its spool again.
/// Protection never waits on this; the gap only records evidence debt.
pub(super) const ARCHIVE_RESTART_MS: i64 = 60_000;

enum Flow {
    Continue,
    /// A stop signal was observed in the pass sampled at `at`.
    Stopped {
        at: i64,
    },
}

enum Advance {
    Adopted,
    Idle(&'static str),
}

/// A degraded archive writer: quote receipts keep their original time and
/// protection keeps running, but no new risk may rely on missing evidence.
pub(super) struct ArchiveDegraded {
    since: i64,
    reason: String,
}

/// The clock sample one loop pass is decided against.
#[derive(Clone, Copy)]
pub(super) struct Now {
    pub(super) now: i64,
    pub(super) day: NaiveDate,
    pub(super) m: u32,
}

/// State the paper loop carries across passes. Fields are declared in reverse
/// of their acquisition order so they drop like the former loop locals: workers
/// and the alert sender first, then the book, then the session and root locks.
pub(super) struct Controller {
    /// The universe rank thread; it reads snapshots and owns nothing.
    rank_worker: rank_worker::RankWorker,
    /// Bumped when the book is replaced, so a rank in flight for the old book
    /// is dropped instead of applied.
    rank_epoch: u64,
    /// Per-stage pass latency, flushed to the book once a minute.
    latency: latency::ControllerLatency,
    pending_universe: Option<prepare::Preparation<Universe>>,
    pending_options: Option<prepare::Preparation<options::OptionUniverse>>,
    /// The archive coverage read, off this thread so a slow archive can never
    /// delay a protective exit.
    pub(super) pending_coverage: Option<prepare::Sweep>,
    coverage_retry_at: i64,
    /// Nightly/pre-open `cash_swing` rebalance plan generation, off this thread
    /// so archive daily-bar reads never block protective exits.
    pending_swing_plan: Option<prepare::SwingPlanJob>,
    swing_plan_retry_at: i64,
    events: Inbox,
    next_maintenance: i64,
    active: bool,
    _choice_watch: Option<choice_watch::ChoiceWatch>,
    quote_reads: quotes::QuoteReads,
    strategy_inputs: strategy_inputs::Inputs,
    pub(in crate::runtime::wide) depth_candidates: Vec<(String, Option<f64>)>,
    volume_history_loaded: bool,
    last_history_check: i64,
    last_readiness: i64,
    readiness_status: serde_json::Value,
    pub(super) history_status: serde_json::Value,
    history_attempt: HistoryAttempts,
    history_worker: Option<preparation::PreparationWorker>,
    read_failures: health::ReadFailures,
    reported: bool,
    retention_status: serde_json::Value,
    last_protection_read: i64,
    pub(in crate::runtime::wide) last_depth: i64,
    last_rank: i64,
    feed_fallback_seen: bool,
    checked_feed_retry: i64,
    index_context: super::IndexContext,
    feed_health: serde_json::Value,
    /// Socket B streams depth; while it does not, its keys use REST.
    pub(in crate::runtime::wide) feed_full_live: bool,
    /// The held, shortlist and research-tape keys the live Full socket
    /// carries. Every other key of those groups is the unstreamed tail the
    /// REST depth read still covers (#53).
    pub(in crate::runtime::wide) feed_carried: BTreeSet<String>,
    /// Derivative families streamed as context, for models and the dashboard.
    derivatives_context: Option<serde_json::Value>,
    scan_telemetry: serde_json::Value,
    previous_fresh_count: Option<u64>,
    feed_worker: Option<super::super::market_feed::Worker>,
    last_scan: i64,
    /// When the scanner was last written to the book.
    last_scanner_checkpoint: i64,
    /// Session date whose `cash_swing` opening rebalance plan is already
    /// terminal (or absent), so `trade_session` skips SQLite lookups per tick.
    swing_plan_done_for: Option<NaiveDate>,
    /// Symbols of currently pending `swing_rebalance_orders` for `config.session`,
    /// pinned to Full depth alongside held positions during the opening window.
    pub(in crate::runtime::wide) pending_swing_keys: BTreeSet<String>,
    scan: Scanner,
    retry: i64,
    rollover_seen: bool,
    /// The calendar notice already emitted, as (event, coverage end). The
    /// coverage end names the loaded calendar, so a new file alerts again.
    calendar_alerted: Option<(Event, String)>,
    /// The provider segment disagreement already reported, if any.
    market_status_alerted: Option<&'static str>,
    /// Low-free-disk-space episode tracker so each low-space episode alerts once.
    low_disk_tracker: super::alerts::LowDiskTracker,
    stale_seen: bool,
    stale_since: Option<i64>,
    /// Held instruments already alerted for their current stale episode.
    stale_mark_alerted: BTreeSet<String>,
    stop_seen: bool,
    halt_seen: bool,
    /// The last health snapshot written to `diagnostics.ndjson`.
    diagnosed_health: health::HealthNote,
    /// The pi lane failure last written to `diagnostics.ndjson`.
    agent_failure: Option<String>,
    session_started: bool,
    last_fresh_receipt: Option<i64>,
    pub(super) archive: Option<capture::Writer>,
    /// Why the archive is not taking receipts, until one is staged again.
    pub(super) archive_degraded: Option<ArchiveDegraded>,
    /// When a degraded archive may try to open its spool again.
    archive_retry_at: i64,
    alerts: Alerts,
    option_retry: i64,
    /// Archive cadence for the pushed chain.
    last_option_depth: i64,
    /// REST cadence for the chain, separate from the archive's: a pushed-chain
    /// archive tick must not starve a silent strike's own read.
    last_option_read: i64,
    option_status: serde_json::Value,
    option_instruments: Vec<Instrument>,
    /// Chain strikes socket B has not touched inside the executable bound; the
    /// REST chain read covers exactly these, not the whole chain.
    feed_chain_silent: Vec<String>,
    option_universe: Option<options::OptionUniverse>,
    /// Shared with the pi lanes' snapshot; replaced, never edited in place.
    tradable: Arc<Vec<Instrument>>,
    tradable_by_key: BTreeMap<String, usize>,
    /// Shared so one pass's session phases can read it beside `&mut self`.
    universe: Option<Arc<Universe>>,
    stopping: Arc<AtomicBool>,
    display_catalog_started: AtomicBool,
    instrument_catalog: Arc<Mutex<Option<crate::runtime::instrument_display::Catalog>>>,
    equity_series: Arc<Mutex<web::EquitySeries>>,
    /// The session directory the dashboard's session routes read.
    session_root: web::SessionRoot,
    index_features: Arc<Mutex<FeatureStore>>,
    feature_store: Arc<Mutex<FeatureStore>>,
    view: Arc<Mutex<serde_json::Value>>,
    /// Builds the dashboard view on the summary publisher thread.
    view_builder: Arc<Mutex<view::build::ViewBuilder>>,
    /// The options executor's fields the pi lanes read, from the last view.
    options_strategy_status: serde_json::Value,
    publish_throttle: view::PublishThrottle,
    loop_generation: u64,
    research_tasks_status: serde_json::Value,
    research_worker: harness::ResearchRuntime,
    /// pi lanes, when the planner has an `agent` block.
    agent: Option<super::super::agent::service::LaneService>,
    /// One strategy executor per running sleeve: cash intraday when the
    /// planner enables `strategy_execution`, options when `options_fallback`
    /// names a strategy. The swing sleeve has no executor yet.
    pub(super) runs: BTreeMap<SleeveId, super::strategy_run::StrategyRun>,
    /// The built-in ranking the last rank pass produced, best first.
    live_ranking: Arc<Vec<super::super::agent::Ranked>>,
    /// The scanner copy the last rank request took, shared with the pi lanes.
    rank_scan: Option<Arc<Scanner>>,
    /// The discovery projection the last rank pass built, with its clock. The
    /// dashboard reuses it instead of projecting the universe again.
    discovery_projection: Option<(i64, Arc<serde_json::Value>)>,
    /// Top-K names the depth read keeps on the research quote tape.
    pub(in crate::runtime::wide) tape: super::tape::TapeWatch,
    event_config_reason: Option<&'static str>,
    event_config: Option<planner::PlannerConfig>,
    pub(super) p: Portfolio,
    /// When `p` was last written to the book. Marks applied since then wait
    /// for [`MARK_CHECKPOINT_MS`] or the next write of any kind.
    last_book_write: i64,
    /// The book binding hashed for one dated book, keyed by its session and
    /// directory so an adopted successor hashes its own.
    binding: Option<(NaiveDate, PathBuf, String)>,
    pub(super) db: Connection,
    lock: AdvisoryLock,
    /// Shared, so a published view reads it without a copy.
    config: Arc<Config>,
    _daily_lock: rollover::ControllerLock,
}

/// Session end as exchange-local epoch millis, or `None` when the configured
/// minute does not name a time on the session date.
fn session_end_ms(c: &Config) -> Option<i64> {
    session_minute_ms(c, c.execution.session_end_minute)
}

pub(super) fn session_minute_ms(c: &Config, minute: u32) -> Option<i64> {
    chrono::NaiveTime::from_num_seconds_from_midnight_opt(minute.saturating_mul(60), 0)
        .and_then(|time| {
            c.session
                .and_time(time)
                .and_local_timezone(nivra_core::time::ist_offset())
                .single()
        })
        .map(|stamp| stamp.timestamp_millis())
}

/// The market's regime from today's fresh scanner samples, the fallback when
/// the index context has no regime facts. `None` until the samples and the
/// session's minute returns can classify it.
pub(crate) fn market_regime(
    cfg: &planner::PlannerConfig,
    scan: &Scanner,
    features: &Mutex<FeatureStore>,
    now: i64,
) -> Option<super::super::agent::RegimeFacts> {
    let regime_cfg = nivra_core::regime::RegimeConfig::default();
    let max_age = cfg
        .discovery
        .as_ref()
        .map_or(super::super::discovery::MAX_QUOTE_FRESHNESS_MS, |d| {
            d.max_scan_age_ms
        });
    let minute_returns = features
        .lock()
        .ok()?
        .market_minute_returns(regime_cfg.min_instruments);
    let inputs = market_regime_inputs(scan, now, max_age, &minute_returns);
    if inputs.instrument_count == 0
        || inputs.minute_count == 0
        || !inputs.session_return.is_finite()
        || !inputs.opening_gap.is_finite()
        || !inputs.realised_volatility.is_finite()
        || !inputs.breadth.is_finite()
    {
        return None;
    }
    let label = nivra_core::regime::classify(&inputs, &regime_cfg).label();
    Some(super::super::agent::RegimeFacts {
        source: "market",
        label,
        session_return: inputs.session_return,
        opening_gap: inputs.opening_gap,
        realised_volatility: inputs.realised_volatility,
        breadth: inputs.breadth,
        instrument_count: inputs.instrument_count,
        minute_count: inputs.minute_count,
    })
}

/// Market regime inputs from today's fresh scanner samples.
fn market_regime_inputs(
    scan: &Scanner,
    now: i64,
    max_age: i64,
    minute_returns: &[f64],
) -> nivra_core::regime::RegimeInputs {
    let mut prior = Vec::new();
    let mut opening = Vec::new();
    let mut current = Vec::new();
    for sample in scan.samples.values() {
        let Some((receipt, close, open)) = sample.regime_references else {
            continue;
        };
        if local(receipt).date_naive() != local(now).date_naive()
            || sample.seen <= 0
            || !now
                .checked_sub(sample.scan_activity.unwrap_or(sample.seen))
                .is_some_and(|age| {
                    (0..=sample.fresh_for_ms.unwrap_or(max_age).min(max_age)).contains(&age)
                })
        {
            continue;
        }
        let Some(price) = sample.current else {
            continue;
        };
        let as_f64 = |p: Price| p.amount().to_f64();
        prior.push(as_f64(close));
        opening.push(as_f64(open));
        current.push(as_f64(price));
    }
    nivra_core::regime::compute_inputs(&prior, &opening, &current, minute_returns)
        .expect("aligned regime slices")
}

fn fresh_drop_alert(
    c: &Config,
    alerts: &Alerts,
    feed_health: &serde_json::Value,
    previous: u64,
    projection: &serde_json::Value,
    fresh_count: u64,
) {
    let mut reasons = projection["screen_reasons"]
        .as_object()
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    reasons.sort_by(|(ak, av), (bk, bv)| bv.as_u64().cmp(&av.as_u64()).then(ak.cmp(bk)));
    let top_reasons = reasons
        .into_iter()
        .take(5)
        .map(|(reason, count)| serde_json::json!({"reason":reason,"count":count}))
        .collect::<Vec<_>>();
    let details = serde_json::json!({
        "previous_fresh_count":previous,
        "fresh_count":fresh_count,
        "stale_count":projection["stale_count"],
        "unseen_count":projection["unseen_count"],
        "top_sample_reasons":top_reasons,
        "state":feed_health["state"],
        "reason":feed_health["reason"],
        "connected":feed_health["connected"],
        "last_heartbeat_age_ms":feed_health["last_heartbeat_age_ms"]
    });
    eprintln!("scanner_fresh_drop {details}");
    alerts.emit(Event::ScannerFreshDrop, c.session, details);
}

/// The private dashboard bearer token: at least 32 ASCII alphanumerics.
fn dashboard_token(c: &Config) -> Result<String> {
    let token = match private(&c.dashboard_token_file) {
        Ok(raw) => raw.trim().to_owned(),
        Err(error) => {
            let code = failure_code(error.as_ref());
            if code == "private_file_required" {
                return Err(Fail::new("private_file_required").into());
            }
            return Err(Fail::new("dashboard_token_unreadable").into());
        }
    };
    if token.len() < 32 || !token.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(Fail::new("dashboard_token_invalid").into());
    }
    Ok(token)
}

/// The executor for a policy that enables `strategy_execution`; none otherwise.
fn strategy_runner(
    c: &Config,
    cfg: Option<&planner::PlannerConfig>,
    notify: Notify,
) -> Result<Option<super::strategy_run::StrategyRun>> {
    let Some(cfg) = cfg.filter(|cfg| cfg.runs_strategies()) else {
        return Ok(None);
    };
    let worker = cfg.effective_strategy_worker();
    let policy = cfg.strategy_policy()?;
    let run = super::strategy_run::StrategyRun::new(
        super::super::strategy_library::Library::at(super::super::strategy_library::root(c)?),
        worker.clone(),
        policy.clone(),
        Some(notify.clone()),
    );
    Ok(Some(run))
}

fn watch_strategy_choices(
    c: &Config,
    active: bool,
    notify: Notify,
) -> Option<choice_watch::ChoiceWatch> {
    active.then_some(())?;
    let watch = super::super::strategy_library::root(c)
        .and_then(|root| choice_watch::ChoiceWatch::start(&root, notify));
    match watch {
        Ok(watch) => Some(watch),
        Err(_) => {
            eprintln!("strategy_choice_watch_unavailable");
            None
        }
    }
}

fn instrument_index(tradable: &[Instrument]) -> BTreeMap<String, usize> {
    tradable
        .iter()
        .enumerate()
        .map(|(index, i)| (i.key.clone(), index))
        .collect()
}

fn load_pi_policy(c: &Config) -> Result<planner::PlannerConfig> {
    let cfg = c.planner()?.ok_or("pi_paper_planner_required")?;
    if !cfg.uses_pi_paper() {
        return Err("pi_paper_planner_required".into());
    }
    Ok(cfg)
}

fn attach_agent(
    db: &mut Connection,
    c: &Config,
    p: &mut Portfolio,
    policy: Result<planner::PlannerConfig>,
) -> Result<
    Option<(
        planner::PlannerConfig,
        super::super::agent::service::LaneService,
    )>,
> {
    let attach = (|| -> Result<_> {
        let cfg = policy?;
        if LIVE_ENABLED || c.strategy != "model_planner_v1" || !cfg.uses_pi_paper() {
            return Err("agent_paper_book_required".into());
        }
        if !p.closed {
            cfg.validate_pi_lanes()?;
        }
        let agent = super::super::agent::service::LaneService::start(c, &cfg)
            .ok_or("pi_paper_service_unavailable")?;
        Ok((cfg, agent))
    })();
    match attach {
        Ok((cfg, agent)) => {
            p.settings.exit_policy = cfg.exit_policy.clone();
            Ok(Some((cfg, agent)))
        }
        Err(error) => {
            planner_incident(db, c, p, millis(), &failure_code(error.as_ref()))?;
            Ok(None)
        }
    }
}

/// Attach the pi lanes for one dated book. A failed attach records its incident
/// and an explicit reason; it never aborts the paper loop.
fn attach_policy(
    db: &mut Connection,
    c: &Config,
    p: &mut Portfolio,
    policy: Result<planner::PlannerConfig>,
) -> Result<(
    Option<planner::PlannerConfig>,
    Option<super::super::agent::service::LaneService>,
    Option<&'static str>,
)> {
    Ok(match attach_agent(db, c, p, policy)? {
        Some((cfg, agent)) => (Some(cfg), Some(agent), None),
        None => (None, None, Some("pi_paper_authority_unavailable")),
    })
}

/// Per-dated-book scanner and feature evidence. Cold start and in-process
/// rollover both build it from the successor policy, so a dated book never
/// inherits another session's scanner preload, feature stores or option state.
pub(super) struct SessionEvidence {
    pub(super) scan: Scanner,
    pub(super) feature_store: FeatureStore,
    /// Separate store: index minute returns must never enter the cash market median.
    pub(super) index_features: FeatureStore,
    pub(super) option_status: serde_json::Value,
}

impl SessionEvidence {
    pub(super) fn load(c: &Config, policy: Option<&planner::PlannerConfig>) -> Result<Self> {
        let preload_max_age = policy
            .and_then(|cfg| cfg.discovery.as_ref())
            .and_then(|d| d.market_feed.as_ref())
            .map_or(0, |feed| feed.metadata_preload_max_age_ms);
        Ok(Self {
            scan: load_scanner(&c.directory, preload_max_age, millis(), &c.execution)?,
            feature_store: session_features(c, policy)?,
            index_features: session_features(c, None)?,
            option_status: if c.nifty_options.enabled {
                serde_json::json!({"status":"waiting_for_spot","reason":"option_spot_unavailable"})
            } else {
                serde_json::json!({"status":"disabled"})
            },
        })
    }
}

fn start_archive(c: &Config) -> Result<capture::Writer> {
    let root = rollover::root(c)?;
    let settings = c.archive_settings()?.clone();
    // A writer that cannot open its spool, attach to the directory or start
    // its thread is a local storage failure. The caller degrades to explicit
    // gaps; it never loses the book or the protective exits.
    capture::Writer::start(&c.directory, &root, settings)
        .map_err(|_| Fail::new("archive_spool_unavailable").into())
}

/// Apply an operator stop whose shutdown died before it reached the book. The
/// stop is written before the request is consumed, so a second crash keeps the
/// request pending and the next start tries again. A closed book is already out
/// of trading: its request is superseded rather than applied.
pub(super) fn recover_interrupted_stop(
    db: &mut Connection,
    c: &Config,
    p: &mut Portfolio,
    now: i64,
) -> Result<()> {
    let intent = shutdown::intent(c, now);
    if intent.kind != shutdown::ShutdownKind::Operator {
        return Ok(());
    }
    if p.closed {
        shutdown::supersede_request(c, now)?;
        return Ok(());
    }
    if !p.stopped {
        shutdown::settle(db, c, p, &intent, now)?;
        eprintln!("controller_start_operator_stop_recovered");
    }
    // The stop is already on record: a failed archive is evidence debt, not a
    // reason to keep the controller from starting.
    if let Err(error) = shutdown::consume(c, &intent, now) {
        eprintln!(
            "controller_start_stop_request_archive_failed {}",
            failure_code(error.as_ref())
        );
    }
    Ok(())
}

impl Controller {
    fn start(c: &Config) -> Result<Self> {
        Self::start_with_dashboard(c, true)
    }

    fn start_with_dashboard(c: &Config, bind_dashboard: bool) -> Result<Self> {
        c.archive_settings()?;
        let _daily_lock = rollover::controller_lock(c)?;
        let config = Arc::new(c.clone());
        let policy = load_pi_policy(c);
        let policy = if c.directory.join("paper.sqlite").is_file() {
            policy
        } else {
            Ok(policy?)
        };
        fs::create_dir_all(&c.directory)?;
        fs::set_permissions(&c.directory, fs::Permissions::from_mode(0o700))?;
        let lock = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(c.directory.join("controller.lock"))?;
        lock.try_lock_exclusive()?;
        let lock = AdvisoryLock::new(lock);
        let mut db = open_book(c)?;
        ensure_actions(&db)?;
        book_db::reconcile(&db)?;
        let mut p = load_wide(&mut db, c)?;
        if let Some(warning) = stopped_restart_warning(&p) {
            eprintln!("{warning}");
        }
        // Before any lane starts: a stop request left by an interrupted
        // shutdown must stop the book rather than let it reopen trading.
        recover_interrupted_stop(&mut db, c, &mut p, millis())?;
        let (event_config, agent, event_config_reason) = attach_policy(&mut db, c, &mut p, policy)?;
        let events = Inbox::new();
        let runs = sleeve_runs(
            strategy_runner(c, event_config.as_ref(), events.notify())?,
            option_inputs::runner(
                c,
                event_config.as_ref(),
                p.options_authority,
                events.notify(),
            )?,
        );
        let choice_watch = watch_strategy_choices(c, !runs.is_empty(), events.notify());
        let quote_reads = quotes::QuoteReads::start(c, events.notify())?;
        let rank_worker = rank_worker::RankWorker::start(events.notify())?;
        if !p.closed {
            p.risk_evaluate(millis())?;
        }
        persist(&mut db, c, &p, millis(), None, None, "wide_reconciled")?;
        let latency = latency::ControllerLatency::load(&db, millis())?;
        let token = dashboard_token(c)?;
        let view = Arc::new(Mutex::new(serde_json::json!({"status":"starting"})));
        let mut evidence = SessionEvidence::load(c, event_config.as_ref())?;
        intraday_restore::restore(c, &mut evidence, millis());
        let SessionEvidence {
            scan,
            feature_store,
            index_features,
            option_status,
        } = evidence;
        let feature_store = Arc::new(Mutex::new(feature_store));
        let index_features = Arc::new(Mutex::new(index_features));
        let equity_series = Arc::new(Mutex::new(web::EquitySeries::new(
            c.dashboard.equity_sample_interval_ms,
            c.dashboard.equity_max_points,
        )));
        // A restart mid-session resumes the session's recorded checkpoints, so
        // today's change and the deepest drawdown still cover the whole day.
        if let Ok(mut series) = equity_series.lock()
            && equity::open(&c.directory)
                .and_then(|db| equity::restore(&db, c.session, &mut series))
                .is_err()
        {
            eprintln!("equity_checkpoint_restore_failed");
        }
        let instrument_catalog = Arc::new(Mutex::new(None));
        let session_root = web::SessionRoot::new(c.directory.clone());
        let display_catalog_started = AtomicBool::new(false);
        if bind_dashboard {
            web::start(
                web::Ctx::new(
                    token,
                    c.dashboard_public_host.clone(),
                    Arc::clone(&view),
                    c.dashboard.clone(),
                )
                .with_session_root(session_root.clone())
                .with_index_series(Arc::clone(&index_features))
                .with_series(
                    Arc::clone(&feature_store),
                    Arc::clone(&equity_series),
                    Arc::clone(&instrument_catalog),
                )
                .with_archive(c.market_archive.clone().map(|settings| {
                    let connect: web::ArchiveConnector =
                        Arc::new(move || market_archive::connect(&settings));
                    connect
                })),
            )?;
        }
        let stopping = Arc::new(AtomicBool::new(false));
        signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&stopping))?;
        signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&stopping))?;
        let universe = if c.directory.join("wide-universe.json").exists() {
            Some(Arc::new(universe::cached(c)?))
        } else {
            None
        };
        // Cash universe plus the bounded option shortlist; the option rows are
        // subscribed and read but never enter the cash scanner projection.
        let tradable = universe
            .as_ref()
            .map(|u| u.instruments.clone())
            .unwrap_or_default();
        if c.nifty_options.enabled {
            // The runtime-only per-segment schedule is never serialized into the
            // cash book; `paper_costs` stays the cash policy.
            p.fee_schedule = Some(c.fee_schedule()?);
        }
        if let Ok(mut catalog) = instrument_catalog.lock() {
            *catalog = universe
                .as_deref()
                .map(|u| super::super::instrument_display::Catalog::new(u.dashboard_projection()));
        }
        super::super::instrument_display::start(c, &instrument_catalog, &display_catalog_started);
        let alerts = Alerts::start(c.alert_webhook_file.as_deref(), true);
        let reported = p.closed && c.directory.join("report.json").is_file();
        let history_attempt = HistoryAttempts::load(&config)?;
        let (archive, archive_failure) = match start_archive(c) {
            Ok(writer) => (Some(writer), None),
            Err(error) => (None, Some(failure_code(error.as_ref()))),
        };
        if let (Some(writer), Some(u)) = (&archive, &universe) {
            writer.offer_universe(u.session, u.instruments.clone());
        }
        let pending_swing_keys: BTreeSet<String> =
            crate::runtime::swing::pending_order_keys(&db, c.session)
                .unwrap_or_default()
                .into_iter()
                .collect();
        let mut controller = Self {
            rank_worker,
            rank_epoch: 0,
            latency,
            pending_universe: None,
            pending_options: None,
            pending_coverage: None,
            coverage_retry_at: 0,
            pending_swing_plan: None,
            swing_plan_retry_at: 0,
            events,
            next_maintenance: 0,
            active: false,
            _choice_watch: choice_watch,
            quote_reads,
            strategy_inputs: strategy_inputs::Inputs::default(),
            depth_candidates: Vec::new(),
            volume_history_loaded: false,
            last_history_check: 0,
            last_readiness: 0,
            readiness_status: serde_json::json!({"status":"unknown","reason":"readiness_not_checked"}),
            history_status: serde_json::json!({"status":"UNKNOWN","reason":"preparation_not_started"}),
            history_attempt,
            history_worker: None,
            read_failures: health::ReadFailures::default(),
            reported,
            retention_status: serde_json::json!({"status":"not_run"}),
            last_protection_read: 0,
            last_depth: 0,
            last_rank: 0,
            feed_fallback_seen: false,
            checked_feed_retry: 0,
            index_context: super::IndexContext::default(),
            feed_health: serde_json::json!({"mode":"rest","fallback":false}),
            feed_full_live: false,
            feed_carried: BTreeSet::new(),
            derivatives_context: None,
            scan_telemetry: serde_json::json!({}),
            previous_fresh_count: None,
            feed_worker: None,
            last_scan: 0,
            last_scanner_checkpoint: millis(),
            swing_plan_done_for: None,
            pending_swing_keys,
            scan,
            retry: 0,
            rollover_seen: false,
            calendar_alerted: None,
            market_status_alerted: None,
            low_disk_tracker: super::alerts::LowDiskTracker::default(),
            stale_seen: false,
            stale_since: None,
            stale_mark_alerted: BTreeSet::new(),
            stop_seen: false,
            halt_seen: false,
            diagnosed_health: health::HealthNote::default(),
            agent_failure: None,
            session_started: false,
            last_fresh_receipt: None,
            archive,
            archive_degraded: None,
            archive_retry_at: 0,
            alerts,
            option_retry: 0,
            last_option_depth: 0,
            last_option_read: 0,
            option_status,
            option_instruments: Vec::new(),
            feed_chain_silent: Vec::new(),
            option_universe: None,
            tradable_by_key: instrument_index(&tradable),
            tradable: Arc::new(tradable),
            universe,
            stopping,
            display_catalog_started,
            instrument_catalog,
            equity_series,
            session_root,
            index_features,
            feature_store,
            view,
            view_builder: Arc::default(),
            options_strategy_status: serde_json::Value::Null,
            publish_throttle: view::PublishThrottle::default(),
            loop_generation: 0,
            research_tasks_status: serde_json::json!({"status":"disabled"}),
            research_worker: harness::ResearchRuntime::default(),
            // The research lane's own slot (#237): never shared with trading turns.
            agent,
            runs,
            live_ranking: Arc::default(),
            rank_scan: None,
            discovery_projection: None,
            tape: super::tape::TapeWatch::default(),
            event_config_reason,
            event_config,
            p,
            last_book_write: millis(),
            binding: None,
            db,
            lock,
            config,
            _daily_lock,
        };
        if let Some(reason) = archive_failure {
            controller.note_archive_gap(reason);
            // A degraded start waits one interval before it reopens the spool,
            // so a missing disk does not cost a syscall on every pass.
            controller.archive_retry_at = millis().saturating_add(ARCHIVE_RESTART_MS);
        }
        Ok(controller)
    }

    /// Publish this pass to the pi lanes: a bounded snapshot of shared
    /// pointers and small values. Triggers, rotation, briefs and turns run
    /// off this thread; only the option chain signal, which reads the live
    /// scanner, runs here. A lane failure never stops the controller:
    /// protection and fills stay deterministic.
    fn agent_tick(&mut self, t: Now, decision_ready: bool, prepared: bool) {
        let (Some(agent), Some(cfg)) = (self.agent.as_mut(), self.event_config.as_ref()) else {
            return;
        };
        let rank_max_age = cfg
            .discovery
            .as_ref()
            .map_or(0, |settings| settings.max_scan_age_ms);
        let ranked_at = self.discovery_projection.as_ref().map_or(0, |(at, _)| *at);
        let ranking = if t.now.saturating_sub(ranked_at).max(0) <= rank_max_age {
            Arc::clone(&self.live_ranking)
        } else {
            Arc::default()
        };
        let strategy_health = self.runs.get_mut(&SleeveId::CashIntraday).and_then(|run| {
            let open = session_minute_ms(&self.config, self.config.execution.session_start_minute)?;
            let close = session_end_ms(&self.config)?;
            Some(run.health(&self.p, t.now, open..close))
        });
        let options_health = self.runs.get_mut(&SleeveId::Options).and_then(|run| {
            let open = session_minute_ms(&self.config, self.config.execution.session_start_minute)?;
            Some(run.health(&self.p, t.now, open..session_end_ms(&self.config)?))
        });
        let options_status: serde_json::Value = {
            let options = &self.options_strategy_status;
            [
                "enabled",
                "state",
                "reason",
                "coverage",
                "calls",
                "failures",
                "skipped",
                "last_call_at_ms",
                "last_failure",
            ]
            .into_iter()
            .filter_map(|key| Some((key.to_owned(), options.get(key)?.clone())))
            .collect()
        };
        let snapshot = super::super::agent::service::LaneSnapshot {
            now: t.now,
            minute: t.m,
            sealed: self.reported && t.day >= self.config.session,
            decision_ready,
            prepared,
            portfolio: Arc::new(self.p.clone()),
            instruments: Arc::clone(&self.tradable),
            ranking,
            scanner: self.rank_scan.clone(),
            features: Arc::clone(&self.feature_store),
            index: (self.config.index_feeds.enabled || self.derivatives_context.is_some())
                .then(|| market_context(&self.index_context, self.derivatives_context.as_ref())),
            regime: self.index_context.regime_facts(),
            strategy_health,
            options_health,
            options_status,
        };
        let phase = agent.phase(&snapshot);
        let signals = agent.record_option_signals(
            &self.scan,
            &self.p,
            super::super::options::spot_quote(&self.index_context, &self.config, t.now).as_ref(),
            (t.now, t.m, phase),
            self.archive.as_ref().map(|writer| &writer.options),
        );
        agent.offer(snapshot);
        self.note_agent_failure(t.now, signals);
    }

    /// Apply or refuse the desk's pending decisions, at the top of a pass.
    pub(super) fn apply_desk_decisions(&mut self, now: i64) {
        let (Some(agent), Some(cfg)) = (self.agent.as_mut(), self.event_config.as_ref()) else {
            return;
        };
        let applied = agent.apply_mailbox(&mut super::super::agent::mailbox::Book {
            c: &self.config,
            cfg,
            db: &mut self.db,
            portfolio: &self.p,
            now,
        });
        self.note_agent_failure(now, applied);
    }

    fn note_agent_failure(&mut self, now: i64, result: Result<()>) {
        match result {
            Ok(()) => self.agent_failure = None,
            Err(error) => {
                let reason = failure_code(error.as_ref());
                eprintln!("agent_lanes_failed reason={reason}");
                // A failure repeated every pass is written once.
                if self.agent_failure.as_deref() != Some(reason.as_str()) {
                    diagnostics::note(
                        &self.config.directory,
                        now,
                        "failure",
                        serde_json::json!({"stage":"agent_lanes","reason":diagnostics::code(&reason)}),
                    );
                    self.agent_failure = Some(reason);
                }
            }
        }
    }

    /// The session's startup evidence: release, book flags and lanes. No
    /// account, path or credential.
    fn note_session(&mut self, event: &str) {
        let p = &self.p;
        diagnostics::note(
            &self.config.directory,
            millis(),
            event,
            serde_json::json!({
                "version":env!("CARGO_PKG_VERSION"),"session":self.config.session,
                "pid":std::process::id(),"halted":p.halted,"stopped":p.stopped,
                "closed":p.closed,"health":diagnostics::code(&p.health),
                "positions":p.positions.len(),"fills":p.fills.len(),
                "agent_lanes":self.agent.is_some(),
                "planner_reason":self.event_config_reason,
            }),
        );
        self.diagnosed_health.reset();
    }

    /// Write the book's health flags, read failures and feed fallback once a
    /// change settles, so a closed day's transitions survive host journal
    /// retention without one line per flapping read.
    fn note_health(&mut self, now: i64) {
        let p = &self.p;
        let failures: BTreeMap<&str, &str> = self
            .read_failures
            .by_lane()
            .iter()
            .map(|(lane, reason)| (*lane, diagnostics::code(reason)))
            .collect();
        let health = serde_json::json!({
            "health":diagnostics::code(&p.health),"halted":p.halted,"stopped":p.stopped,
            "closed":p.closed,
            "read_failure":self.read_failures.trading().map(diagnostics::code),
            "read_failures":failures,
            "feed_fallback":self.feed_health["fallback"],
        });
        if let Some(health) = self.diagnosed_health.settle(health, now) {
            diagnostics::note(&self.config.directory, now, "health_transition", health);
        }
    }

    /// The gate that stops new risk without stopping protection.
    pub(super) fn buy_gate(&self) -> Option<&'static str> {
        self.archive_degraded
            .is_some()
            .then_some("archive_unavailable")
    }

    /// Record the archive loss once per outage. A receipt that could not be
    /// staged is already an explicit gap in the book; this adds the operator's
    /// alert and a diagnostics line without repeating either every read.
    fn note_archive_gap(&mut self, reason: String) {
        if self.archive_degraded.is_some() {
            return;
        }
        let at = millis();
        eprintln!("archive_write_degraded reason={reason}");
        diagnostics::note(
            &self.config.directory,
            at,
            "archive_degraded",
            serde_json::json!({"reason":diagnostics::code(&reason)}),
        );
        self.alerts.emit(
            Event::ArchiveGap,
            self.config.session,
            serde_json::json!({"reason":diagnostics::code(&reason)}),
        );
        self.archive_degraded = Some(ArchiveDegraded { since: at, reason });
    }

    /// A receipt reached the archive again, so its evidence is durable and new
    /// risk may resume on the next pass.
    fn note_archive_staged(&mut self) {
        if self.archive_degraded.take().is_some() {
            diagnostics::note(
                &self.config.directory,
                millis(),
                "archive_recovered",
                serde_json::json!({}),
            );
        }
    }

    pub(super) fn note_read_outcome(&mut self, outcome: &ReadOutcome) {
        match &outcome.archive {
            Some(reason) => self.note_archive_gap(reason.clone()),
            None if outcome.staged => self.note_archive_staged(),
            None => {}
        }
    }

    /// A receipt reached the archive through a writer this pass started. The
    /// gap ends here, not when a spool merely exists.
    fn note_archive_restarted(&mut self, writer: capture::Writer) {
        if let Some(u) = &self.universe {
            writer.offer_universe(u.session, u.instruments.clone());
        }
        self.archive = Some(writer);
        if self.archive_degraded.take().is_some() {
            diagnostics::note(
                &self.config.directory,
                millis(),
                "archive_spool_restored",
                serde_json::json!({}),
            );
        }
    }

    /// Open the spool again after the storage problem that stopped it. The book
    /// keeps protecting without a writer; this only restores evidence capture.
    fn retry_archive(&mut self, now: i64) {
        if self.archive.is_some() || now < self.archive_retry_at {
            return;
        }
        self.archive_retry_at = now.saturating_add(ARCHIVE_RESTART_MS);
        match start_archive(&self.config) {
            Ok(writer) => self.note_archive_restarted(writer),
            Err(error) => {
                eprintln!(
                    "archive_spool_retry_failed reason={}",
                    failure_code(error.as_ref())
                )
            }
        }
    }

    pub(super) fn record_archive_gaps(&mut self, now: i64) -> Result<()> {
        self.retry_archive(now);
        let Some(writer) = &self.archive else {
            return Ok(());
        };
        let dropped = writer.take_dropped();
        if dropped > 0 {
            if let Err(error) = capture::record_gap(&self.db, dropped) {
                writer.restore_dropped(dropped);
                return Err(error);
            }
            self.alerts.emit(
                Event::ArchiveGap,
                self.config.session,
                serde_json::json!({"dropped_batches":dropped}),
            );
        }
        for session in writer.prior_gaps() {
            self.alerts.emit(
                Event::ArchiveGap,
                session,
                serde_json::json!({"dropped_batches":1}),
            );
        }
        Ok(())
    }

    pub(super) fn stop_archive(&mut self) -> Result<()> {
        if let Some(writer) = &mut self.archive {
            writer.stop();
        }
        self.record_archive_gaps(millis())?;
        self.archive = None;
        Ok(())
    }

    /// The book binding of the current dated book, hashed once per book.
    pub(super) fn binding(&mut self) -> Result<String> {
        let c = &self.config;
        if let Some((session, directory, binding)) = &self.binding
            && *session == c.session
            && *directory == c.directory
        {
            return Ok(binding.clone());
        }
        let binding = book_binding(c)?;
        self.binding = Some((c.session, c.directory.clone(), binding.clone()));
        Ok(binding)
    }

    /// Write the book with the cached binding.
    pub(super) fn persist_book(
        &mut self,
        at: i64,
        receipt: Option<i64>,
        raw: Option<&str>,
        event: &str,
    ) -> Result<()> {
        let binding = self.binding()?;
        let started = std::time::Instant::now();
        persist_bound(
            &mut self.db,
            &binding,
            &self.config,
            &self.p,
            at,
            receipt,
            raw,
            event,
        )?;
        self.latency
            .record(latency::Stage::PersistBook, started.elapsed());
        self.last_book_write = at;
        Ok(())
    }

    /// Checkpoint open-position marks only, without rewriting ledger logs or
    /// metadata on mark-only ticks.
    pub(super) fn checkpoint_marks(&mut self, at: i64) -> Result<()> {
        book_db::checkpoint_marks(&mut self.db, &self.p)?;
        self.last_book_write = at;
        Ok(())
    }

    /// Held positions plus pending opening swing rebalance order instruments
    /// so Socket B streams executable depth for swing buys as well as exits.
    pub(super) fn held_and_swing_instruments(&self) -> Vec<Instrument> {
        held_and_swing_instruments(
            &self.p,
            &self.pending_swing_keys,
            &self.tradable_by_key,
            &self.tradable,
        )
    }

    /// Advance the options sleeve authority in `sleeve_authority` atomically
    /// with `BookStore`, syncing `Portfolio::options_authority` and updating
    /// the options `StrategyRun` slot only when flat on a new `Active` grant.
    /// No-op ticks avoid opening a SQLite transaction.
    pub(super) fn advance_options_authority(&mut self, minute: u32, now: i64) -> Result<()> {
        if !self.config.nifty_options.enabled || self.p.closed {
            return Ok(());
        }
        let schedule = self.config.sleeves.options.slot_schedule;
        let flat = !self
            .p
            .positions
            .values()
            .any(|position| position.sleeve == SleeveId::Options);
        if let Some(current) = self.p.options_authority
            && current.advance(&schedule, minute, now, flat) == current
        {
            if let nivra_core::book::OptionsAuthority::Active { slot, .. } = current
                && let Some(run) = self.runs.get_mut(&SleeveId::Options)
            {
                run.set_policy_slot(Some(slot));
            }
            return Ok(());
        }
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let change = nivra_store::book_store::advance_options_tx(&tx, &schedule, minute, now)
            .map_err(|e| Fail::new(e.0))?;
        tx.commit()?;
        self.p.options_authority = Some(change.after);
        if let nivra_core::book::OptionsAuthority::Active { slot, .. } = change.after
            && let Some(run) = self.runs.get_mut(&SleeveId::Options)
        {
            run.set_policy_slot(Some(slot));
        }
        if change.became_stuck() {
            diagnostics::note(
                &self.config.directory,
                now,
                "options_slot_stuck",
                serde_json::json!({
                    "minute": minute,
                    "generation": change.after.generation(),
                }),
            );
        }
        Ok(())
    }

    /// Add the pass latency counts to the book once a minute, or now when
    /// `force` is set. Telemetry: a failed write is reported and the counts
    /// wait for the next flush.
    pub(super) fn flush_latency(&mut self, now: i64, force: bool) {
        let flushed = if force {
            self.latency.flush(&mut self.db, now)
        } else {
            self.latency.flush_due(&mut self.db, now)
        };
        if let Err(error) = flushed {
            eprintln!(
                "controller_latency_flush_failed reason={}",
                failure_code(error.as_ref())
            );
        }
    }

    /// Cancel workers, then settle the book for an operator or service stop.
    fn stop(mut self, now: i64) -> Result<()> {
        self.stop_archive()?;
        self.flush_latency(now, true);
        for run in self.runs.values_mut() {
            run.retire_call(&self.db, now)?;
        }
        let mut intent = shutdown::intent(&self.config, now);
        if let Some(worker) = self.history_worker.take() {
            worker.cancel();
            if intent.kind == shutdown::ShutdownKind::Service {
                intent.history = self.settle_cancelled_history(worker);
            }
        }
        if let Some(agent) = self.agent.take() {
            agent.stop();
        }
        let details = shutdown::settle(&mut self.db, &self.config, &mut self.p, &intent, now)?;
        // After the stop is on record: a restart resumes from this scanner,
        // and a failed write only costs it the scanner's last half minute.
        // The rank worker stops first, so its older copy cannot land after.
        self.rank_worker.stop();
        if let Err(error) = write_scanner(&self.config.directory, "stop", &self.scan) {
            eprintln!(
                "scanner_checkpoint_failed reason={}",
                failure_code(error.as_ref())
            );
        }
        // Consumed last: the request is evidence for a stop that is already
        // recorded, so a crash here leaves the stop and only a stale request.
        let archived = shutdown::consume(&self.config, &intent, now)
            .map_err(|error| failure_code(error.as_ref()));
        eprintln!("controller_shutdown kind={}", intent.kind.as_str());
        diagnostics::note(
            &self.config.directory,
            now,
            "shutdown",
            serde_json::json!({
                "kind":intent.kind.as_str(),"halted":self.p.halted,
                "stopped":self.p.stopped,"closed":self.p.closed,
                "stop_request_archive":match &archived {
                    Ok(name) => serde_json::json!(name),
                    Err(code) => serde_json::json!({"failure":code}),
                }
            }),
        );
        self.alerts.emit(Event::Stop, self.config.session, details);
        self.alerts.finish();
        Ok(())
    }
}

/// Index levels plus the streamed derivative families: non-tradeable context
/// for models and the dashboard.
fn market_context(
    index: &super::IndexContext,
    derivatives: Option<&serde_json::Value>,
) -> serde_json::Value {
    let mut context = index.json();
    if let Some(derivatives) = derivatives {
        context["derivatives"] = derivatives.clone();
    }
    context
}

/// The running executors keyed by the sleeve each trades.
fn sleeve_runs(
    cash: Option<super::strategy_run::StrategyRun>,
    options: Option<super::strategy_run::StrategyRun>,
) -> BTreeMap<SleeveId, super::strategy_run::StrategyRun> {
    [(SleeveId::CashIntraday, cash), (SleeveId::Options, options)]
        .into_iter()
        .filter_map(|(sleeve, run)| Some((sleeve, run?)))
        .collect()
}

/// Held positions plus pending opening swing rebalance order instruments so
/// Socket B streams executable depth for swing buys as well as exits.
pub(super) fn held_and_swing_instruments(
    p: &Portfolio,
    pending_swing_keys: &BTreeSet<String>,
    tradable_by_key: &BTreeMap<String, usize>,
    tradable: &[Instrument],
) -> Vec<Instrument> {
    let mut out: Vec<Instrument> = p.positions.values().map(|p| p.instrument.clone()).collect();
    for key in pending_swing_keys {
        if !p.positions.contains_key(key)
            && let Some(&index) = tradable_by_key.get(key)
        {
            out.push(tradable[index].clone());
        }
    }
    out
}
