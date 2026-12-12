//! The controller's side of the pi lanes. Each pass the controller publishes
//! a bounded, immutable [`LaneSnapshot`] and applies the desk's pending
//! decisions; everything else runs off the controller thread. A coordinator
//! thread fires triggers, journals each as a durable lane job, rotates the
//! sleeves and hands batches to two workers: a persistent desk worker and a
//! background worker that research, review and the research loop share in
//! turn. Option chain signals go to the archive and start no turn.
use super::brief::RegimeFacts;
use super::client::AgentClient;
use super::mailbox;
use super::triggers::{Phase, Ranked};
use super::{AgentSettings, Lane};
use crate::runtime::market_archive::options::OptionWriter;
use crate::runtime::options::{SpotQuote, chain, signal};
use crate::runtime::planner::{Backend, PlannerConfig};
use crate::runtime::strategy_rotation::selection::SelectionRecord;
use crate::runtime::wide::strategy_run::StrategyHealth;
use crate::runtime::{Config, Result, decision_evidence};
use nivra_core::execution::{Instrument, Portfolio, Scanner};
use nivra_core::feature_store::FeatureStore;
use nivra_store::market_archive::options::OptionEvidence;
use nivra_store::research_memory::Store;
use serde_json::{Value, json};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

mod coordinator;
mod menu;
mod rotation;
mod worker;

pub(crate) use worker::WorkerKind;

/// How often the controller looks for decisions posted by another process,
/// such as `nivra agent-turn`, without being told.
const MAILBOX_POLL_MS: i64 = 60_000;

/// Serves intraday context from the evidence snapshot a turn captured. It
/// never calls a model: pi owns every model call.
pub(crate) struct LaneBackend(pub Option<decision_evidence::Snapshot>);

impl Backend for LaneBackend {
    fn intraday_context(&mut self, keys: &[String], at: i64) -> Option<Result<Value>> {
        self.0.as_ref().map(|snapshot| snapshot.read(keys, at))
    }
}

/// The live ranking from a discovery projection: its prospects, best first,
/// scored by the sampled move in bps.
pub(crate) fn ranking(projection: &Value) -> Vec<Ranked> {
    projection["prospects"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            Some(Ranked {
                instrument_key: row["instrument_key"].as_str()?.to_owned(),
                score: row["sample_change_bps"]
                    .as_f64()
                    .filter(|score| score.is_finite())?,
            })
        })
        .collect()
}

/// What one controller pass offers the lanes. Bounded and immutable: shared
/// pointers to state the controller already holds and small values, never a
/// copy of the scanner. The scanner is the copy the last rank request took.
pub(crate) struct LaneSnapshot {
    pub now: i64,
    pub minute: u32,
    pub sealed: bool,
    pub decision_ready: bool,
    /// History, universe and book are ready for today's session, before or
    /// during it: the pre-open strategy choice may run.
    pub prepared: bool,
    pub portfolio: Arc<Portfolio>,
    pub instruments: Arc<Vec<Instrument>>,
    pub ranking: Arc<Vec<Ranked>>,
    pub scanner: Option<Arc<Scanner>>,
    /// Locked only while a turn's evidence snapshot is captured, so the
    /// strategy worker never waits on a model turn.
    pub features: Arc<Mutex<FeatureStore>>,
    pub index: Option<Value>,
    /// The index feeds' regime; the coordinator falls back to the market's.
    pub regime: Option<RegimeFacts>,
    pub strategy_health: Option<StrategyHealth>,
    pub options_health: Option<StrategyHealth>,
    /// The options executor's last published status, for the desk brief.
    pub options_status: Value,
}

/// How a lane worker starts its agent process; tests pass a scripted one.
pub(crate) type SpawnAgent = Arc<dyn Fn(WorkerKind) -> Result<AgentClient> + Send + Sync>;

/// The lanes' clock in epoch milliseconds.
pub(crate) type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// What the coordinator hears from the controller and the workers.
enum Notice {
    Snapshot,
    Finished(WorkerKind, Box<worker::Finished>),
    Stop,
}

/// State the controller and the coordinator share.
#[derive(Default)]
pub(super) struct Shared {
    snapshot: Mutex<Option<Arc<LaneSnapshot>>>,
    status: Mutex<(Value, Value)>,
    /// A decision was posted since the controller last applied the mailbox.
    mailbox: AtomicBool,
}

impl Shared {
    pub(super) fn take_snapshot(&self) -> Option<Arc<LaneSnapshot>> {
        self.snapshot.lock().ok()?.take()
    }
    pub(super) fn publish(&self, status: Value, research_loop: Value) {
        if let Ok(mut slot) = self.status.lock() {
            *slot = (status, research_loop);
        }
    }
    pub(super) fn decision_posted(&self) {
        self.mailbox.store(true, Ordering::Release);
    }
}

/// Everything that starts a coordinator, kept so a dead one can be started
/// again.
#[derive(Clone)]
struct Start {
    c: Arc<Config>,
    cfg: Arc<PlannerConfig>,
    settings: AgentSettings,
    spawn: SpawnAgent,
    clock: Clock,
}

pub(crate) struct LaneService {
    start: Start,
    shared: Arc<Shared>,
    notices: Sender<Notice>,
    coordinator: Option<JoinHandle<()>>,
    option_signals: signal::SignalState,
    /// Why the chain could not be built, journalled once per change.
    chain_failure: Option<String>,
    mailbox_checked_ms: i64,
    /// The controller's one connection to the mailbox, opened on first use,
    /// so a read never opens the record again.
    mailbox: Option<Store>,
}

pub(super) fn append(c: &Config, file: &str, line: &Value) -> Result<()> {
    let root = super::lanes::root(c);
    super::lanes::private_dir(&root)?;
    let mut out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(root.join(file))?;
    let mut bytes = serde_json::to_vec(line)?;
    bytes.push(b'\n');
    out.lock()?;
    out.write_all(&bytes)?;
    Ok(out.sync_all()?)
}

/// Keep the sleeve's selection record and journal it when it changed.
pub(super) fn record_selection(c: &Config, record: &SelectionRecord) -> Result<bool> {
    let changed = SelectionRecord::write(c, record)?;
    if changed {
        append(
            c,
            "triggers.ndjson",
            &json!({"event":"selection","lane":Lane::Desk,"at_ms":record.at_ms,"record":record}),
        )?;
    }
    Ok(changed)
}

impl LaneService {
    /// `None` without a `planner.agent` block: no agent process, no triggers.
    pub(crate) fn start(c: &Config, cfg: &PlannerConfig) -> Option<Self> {
        let settings = cfg.agent.clone()?;
        let spawn_settings = settings.clone();
        Self::start_with(
            c,
            cfg,
            Arc::new(move |_| AgentClient::spawn(&spawn_settings, &[])),
            Arc::new(crate::runtime::millis),
        )
    }

    /// Start the lanes with `spawn` starting each worker's agent.
    pub(crate) fn start_with(
        c: &Config,
        cfg: &PlannerConfig,
        spawn: SpawnAgent,
        clock: Clock,
    ) -> Option<Self> {
        let start = Start {
            c: Arc::new(c.clone()),
            cfg: Arc::new(cfg.clone()),
            settings: cfg.agent.clone()?,
            spawn,
            clock,
        };
        let shared = Arc::new(Shared::default());
        // A restart reconciles what an earlier process left in the mailbox.
        shared.mailbox.store(true, Ordering::Release);
        let (notices, coordinator) = coordinator::spawn(start.clone(), Arc::clone(&shared)).ok()?;
        Some(Self {
            start,
            shared,
            notices,
            coordinator: Some(coordinator),
            option_signals: signal::SignalState::default(),
            chain_failure: None,
            mailbox_checked_ms: i64::MIN,
            mailbox: None,
        })
    }

    /// Hand the coordinator this pass. A snapshot it has not read yet is
    /// replaced, never queued.
    pub(crate) fn offer(&mut self, snapshot: LaneSnapshot) {
        self.supervise();
        let replaced = match self.shared.snapshot.lock() {
            Ok(mut slot) => slot.replace(Arc::new(snapshot)).is_some(),
            Err(_) => return,
        };
        if !replaced {
            let _ = self.notices.send(Notice::Snapshot);
        }
    }

    /// Start the coordinator again when it died. Its jobs wait in the store.
    fn supervise(&mut self) {
        if !self
            .coordinator
            .as_ref()
            .is_some_and(JoinHandle::is_finished)
        {
            return;
        }
        if let Some(dead) = self.coordinator.take() {
            let _ = dead.join();
        }
        crate::runtime::diagnostics::note(
            &self.start.c.directory,
            (self.start.clock)(),
            "agent_coordinator_restarted",
            json!({}),
        );
        if let Ok((notices, handle)) =
            coordinator::spawn(self.start.clone(), Arc::clone(&self.shared))
        {
            // A snapshot left in the slot had a notice on the old channel.
            let _ = notices.send(Notice::Snapshot);
            self.notices = notices;
            self.coordinator = Some(handle);
        }
    }

    /// The research loop: its last step, budget left and latest verdict.
    pub(crate) fn research_loop_status(&self) -> Value {
        self.shared
            .status
            .lock()
            .map(|status| status.1.clone())
            .unwrap_or(Value::Null)
    }

    pub(crate) fn status(&self) -> Value {
        self.shared
            .status
            .lock()
            .map(|status| status.0.clone())
            .unwrap_or_else(|_| json!({"status":"unavailable"}))
    }

    /// Ranks of the live ranking that count as the top K.
    pub(crate) fn top_k(&self) -> usize {
        self.start.settings.triggers().desk.top_k
    }

    /// Apply or refuse the desk's pending decisions when one was posted, and
    /// once a minute for decisions another process posted.
    pub(crate) fn apply_mailbox(&mut self, book: &mut mailbox::Book<'_>) -> Result<()> {
        let told = self.shared.mailbox.swap(false, Ordering::AcqRel);
        if !told && book.now.saturating_sub(self.mailbox_checked_ms) < MAILBOX_POLL_MS {
            return Ok(());
        }
        self.mailbox_checked_ms = book.now;
        let store = match &mut self.mailbox {
            Some(store) => Ok(store),
            None => {
                crate::runtime::autoresearch::open(book.c).map(|store| self.mailbox.insert(store))
            }
        };
        store
            .and_then(|store| mailbox::apply_pending(store, book))
            .inspect_err(|_| self.shared.mailbox.store(true, Ordering::Release))?;
        Ok(())
    }

    /// Archive this scan's option chain when it moved past a signal
    /// threshold. Needs options enabled, the universe and a fresh spot. It
    /// reads the live scanner, so it stays on the controller.
    pub(in crate::runtime) fn record_option_signals(
        &mut self,
        scanner: &Scanner,
        portfolio: &Portfolio,
        spot: Option<&SpotQuote>,
        (now, minute, phase): (i64, u32, Phase),
        archive: Option<&OptionWriter>,
    ) -> Result<()> {
        let c = &*self.start.c;
        let (Some(catalog), Some(spot)) = (portfolio.options.as_ref(), spot) else {
            return Ok(());
        };
        let settings = self.start.settings.triggers().fo;
        let chain = match chain::near_money(
            catalog,
            scanner,
            portfolio,
            spot,
            c.session,
            now,
            settings.strikes_near,
        ) {
            Ok(chain) => chain,
            Err(error) => {
                let failure = crate::runtime::harness::failure_reason(error.as_ref());
                if self.chain_failure.as_deref() != Some(failure.as_str()) {
                    append(
                        c,
                        "triggers.ndjson",
                        &json!({"event":"fo_chain_unavailable","at_ms":now,"reason":failure}),
                    )?;
                    self.chain_failure = Some(failure);
                }
                return Ok(());
            }
        };
        self.chain_failure = None;
        let signals =
            self.option_signals
                .observe(&settings, &chain, now, minute, phase == Phase::Open);
        if !signals.is_empty()
            && let Some(writer) = archive
        {
            let observation = signal::observation(&settings, &chain, scanner, spot, &signals);
            writer.offer(c.session, now, OptionEvidence::Gate(observation));
        }
        Ok(())
    }

    /// The session phase the lanes see at this minute.
    pub(crate) fn phase(&self, snapshot: &LaneSnapshot) -> Phase {
        coordinator::phase(&self.start.c, &self.start.settings, snapshot)
    }

    /// Abort the running turns and wait for the workers to shut their agents
    /// down. Running jobs stay `running` in the store; the next start puts
    /// them back in the queue.
    pub(crate) fn stop(mut self) {
        let _ = self.notices.send(Notice::Stop);
        if let Some(coordinator) = self.coordinator.take() {
            let _ = coordinator.join();
        }
    }
}

/// Stop flag the workers' turns poll.
pub(super) type StopFlag = Arc<AtomicBool>;
