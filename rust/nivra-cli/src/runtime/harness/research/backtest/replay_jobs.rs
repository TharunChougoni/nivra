//! Strategy replays run in the background. `backtest` starts one and answers
//! with its task ID at once; `backtest_status` and `backtest_result` read the
//! job record. A replay over several full sessions takes minutes, longer than
//! a lane turn should wait.
//!
//! Replays share the research compute slot with every other compute-heavy job.
//! A replay request queues behind the running job instead of trying the slot
//! once: one worker thread per process takes the next queued replay, waits for
//! the slot to free and then runs it. The queue is bounded, and a job queued
//! when its process stops is abandoned, exactly like a running one.
use super::*;
use crate::runtime::strategy_library::Author;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// Task IDs of strategy replays start with this prefix; bar jobs never do.
const PREFIX: &str = "replay-";

/// The only revision a replay job has; the tools still pass one.
const REVISION: u32 = 1;

/// Replays one book accepts before it refuses more: the running one and those
/// waiting for the compute slot.
const MAX_JOBS: usize = 8;

/// How long a queued replay waits for the compute slot before it ends as
/// `research_compute_busy`, the answer a single attempt used to give.
const SLOT_WAIT: Duration = Duration::from_secs(15 * 60);

/// How often a queued replay looks for the compute slot.
const SLOT_POLL: Duration = Duration::from_secs(1);

/// One replay waiting for the compute slot.
struct Queued {
    c: Config,
    cfg: PlannerConfig,
    candidate: CandidateComputeSettings,
    author: Author,
    args: BacktestArgs,
    strategy: String,
    task_id: String,
    path: PathBuf,
    now: i64,
    record: Value,
    /// When the request arrived, so a replay that never gets the slot ends
    /// instead of waiting forever.
    queued_at: Instant,
}

#[derive(Default)]
struct Queue {
    /// Accepted replays that have not started, oldest first.
    waiting: VecDeque<Queued>,
    /// Task ids this process accepted and has not finished, with the book's
    /// job directory: queued or running.
    live: BTreeMap<String, PathBuf>,
    /// The one worker thread that takes the next replay, if it is up.
    worker: Option<std::thread::JoinHandle<()>>,
}

static QUEUE: LazyLock<(Mutex<Queue>, Condvar)> = LazyLock::new(Default::default);

pub(crate) fn is_replay_job(task_id: &str) -> bool {
    task_id.starts_with(PREFIX)
}

fn root(c: &Config) -> Result<PathBuf> {
    Ok(crate::runtime::rollover::root(c)?.join("strategy-replay-jobs"))
}

fn record_path(c: &Config, task_id: &str) -> Result<PathBuf> {
    let id = task_id
        .strip_prefix(PREFIX)
        .filter(|id| id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("candidate_task_unavailable")?;
    Ok(root(c)?.join(format!("{id}.json")))
}

fn write_record(path: &Path, record: &Value) -> Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, serde_json::to_vec(record)?)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    fs::rename(tmp, path)?;
    Ok(())
}

/// Lower this thread's CPU priority so the paper controller keeps the cores.
fn yield_cpu() {
    // On Linux a thread ID names that thread alone for setpriority.
    let _ = rustix::process::setpriority_process(Some(rustix::thread::gettid()), 10);
}

/// Start a strategy replay behind any replay already running and return its
/// task ID. The job record says `queued` until the worker takes it.
pub(crate) fn start(
    c: &Config,
    cfg: &PlannerConfig,
    candidate: &CandidateComputeSettings,
    author: Author,
    args: &BacktestArgs,
    strategy: String,
    now: i64,
) -> Result<Value> {
    let id = &digest(format!("{}\0{now}\0{}", args.task_key, std::process::id()).as_bytes())[..16];
    let task_id = format!("{PREFIX}{id}");
    let directory = root(c)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)?;
    let directory_of = directory.clone();
    let path = record_path(c, &task_id)?;
    let record = json!({
        "task_id":task_id,"revision":REVISION,"task_key":args.task_key,"strategy":strategy,
        "dataset_id":args.dataset_id,
        "requested_by":{
            "lane":author.lane,"turn_id":author.turn_id,
            "session":author.session.map(|day| day.to_string()),
        },
        "status":"queued","submitted_ms":now,"pid":std::process::id(),
    });
    let queued = Queued {
        c: c.clone(),
        cfg: cfg.clone(),
        candidate: candidate.clone(),
        author,
        args: args.clone(),
        strategy,
        task_id: task_id.clone(),
        path: path.clone(),
        now,
        record: record.clone(),
        queued_at: Instant::now(),
    };
    let (lock, ready) = &*QUEUE;
    let ahead = {
        let mut queue = lock.lock().map_err(|_| "replay_jobs_lock")?;
        let held = queue
            .live
            .values()
            .filter(|directory| **directory == directory_of)
            .count();
        if held >= MAX_JOBS {
            return Ok(not_dispatched("strategy_replay_queue_full"));
        }
        write_record(&path, &record)?;
        queue.live.insert(task_id.clone(), directory_of.clone());
        let ahead = queue.waiting.len();
        queue.waiting.push_back(queued);
        ahead
    };
    if ensure_worker(lock).is_err() {
        abandon(&task_id, &path, "strategy_replay_worker_unavailable");
        return Ok(not_dispatched("strategy_replay_worker_unavailable"));
    }
    ready.notify_one();
    Ok(json!({
        "status":"pending","task_id":task_id,"revision":REVISION,"queued_ahead":ahead,
        "next_condition":"call backtest_status, then backtest_result once it reports finished"
    }))
}

/// Start the queue's worker when it is not running.
fn ensure_worker(lock: &Mutex<Queue>) -> std::result::Result<(), ()> {
    let mut queue = lock.lock().map_err(|_| ())?;
    if queue
        .worker
        .as_ref()
        .is_some_and(|worker| !worker.is_finished())
    {
        return Ok(());
    }
    match std::thread::Builder::new()
        .name("strategy-replay".into())
        .spawn(run_queue)
    {
        Ok(worker) => {
            queue.worker = Some(worker);
            Ok(())
        }
        Err(_) => Err(()),
    }
}

/// The one replay worker: take the oldest queued replay whose compute slot is
/// free, run it, then take the next. A replay for a book whose slot is busy
/// never holds up one that can start.
fn run_queue() {
    yield_cpu();
    let (lock, ready) = &*QUEUE;
    loop {
        let mut queue = match lock.lock() {
            Ok(queue) => queue,
            Err(_) => return,
        };
        match take_startable(&mut queue) {
            Some((queued, slot)) => {
                drop(queue);
                run(queued, slot);
            }
            None => {
                if ready.wait_timeout(queue, SLOT_POLL).is_err() {
                    return;
                }
            }
        }
    }
}

/// Expire replays that waited too long and take the first one the compute slot
/// lets through. The caller holds the queue lock.
fn take_startable(queue: &mut Queue) -> Option<(Queued, AdvisoryLock)> {
    let mut index = 0;
    while index < queue.waiting.len() {
        if queue.waiting[index].queued_at.elapsed() >= SLOT_WAIT {
            let Some(expired) = queue.waiting.remove(index) else {
                break;
            };
            abandon(&expired.task_id, &expired.path, "research_compute_busy");
            continue;
        }
        let Some(job) = queue.waiting.get(index) else {
            break;
        };
        if let Ok(Some(slot)) = super::super::compute_slot(&job.c) {
            let Some(job) = queue.waiting.remove(index) else {
                break;
            };
            return Some((job, slot));
        }
        index += 1;
    }
    None
}

/// Run one queued replay under the compute slot it now holds and keep its
/// result.
fn run(mut queued: Queued, slot: AdvisoryLock) {
    yield_cpu();
    queued.record["status"] = json!("running");
    queued.record["started_ms"] = json!(crate::runtime::millis());
    let _ = write_record(&queued.path, &queued.record);
    let result = strategy_backtest(
        &queued.c,
        &queued.cfg,
        &queued.candidate,
        queued.author.clone(),
        &queued.args,
        queued.now,
        &|| false,
        None,
        Some(&slot),
    )
    .unwrap_or_else(|error| not_dispatched(&crate::runtime::failure_code(error.as_ref())));
    // The slot goes back before the report is written, so the next replay or
    // research job is not held up by this one's bookkeeping.
    drop(slot);
    mirror(
        &queued.c,
        &queued.cfg,
        &queued.strategy,
        &queued.args,
        &result,
    );
    queued.record["status"] = json!("finished");
    queued.record["finished_ms"] = json!(crate::runtime::millis());
    queued.record["result"] = result;
    let _ = write_record(&queued.path, &queued.record);
    finish(&queued.task_id);
}

fn finish(task_id: &str) {
    let (lock, _) = &*QUEUE;
    if let Ok(mut queue) = lock.lock() {
        queue.live.remove(task_id);
    }
}

/// A replay that never started: its record says what stopped it and no worker
/// will pick it up.
fn abandon(task_id: &str, path: &Path, reason: &str) {
    finish(task_id);
    let record = json!({
        "task_id":task_id,"revision":REVISION,"status":"finished","finished_ms":crate::runtime::millis(),
        "result":not_dispatched(reason),
    });
    let _ = write_record(path, &record);
}

/// Keep the finished replay in the research workspace beside its source.
fn mirror(c: &Config, cfg: &PlannerConfig, strategy: &str, args: &BacktestArgs, result: &Value) {
    let replay = crate::runtime::workspace::research::Replay {
        strategy,
        source: args.source.as_bytes(),
        params: &args.params,
        result,
    };
    let _ = crate::runtime::workspace::WorkspaceRoot::research(c, cfg)
        .and_then(|root| crate::runtime::workspace::research::record_replay(&root, &replay));
}

fn load(c: &Config, task_id: &str) -> Result<Value> {
    let bytes = crate::read_bounded(&record_path(c, task_id)?, 32 * 1024 * 1024)
        .map_err(|_| "candidate_task_unavailable")?;
    let mut record: Value = serde_json::from_slice(&bytes)?;
    let live = {
        let (lock, _) = &*QUEUE;
        lock.lock()
            .map_err(|_| "replay_jobs_lock")?
            .live
            .contains_key(task_id)
    };
    if matches!(record["status"].as_str(), Some("queued" | "running")) && !live {
        record["status"] = json!("abandoned");
        record["reason"] = json!("strategy_replay_process_stopped");
    }
    Ok(record)
}

pub(crate) fn status(c: &Config, task_id: &str) -> Result<Value> {
    let record = load(c, task_id)?;
    Ok(json!({
        "task_id":record["task_id"],"revision":REVISION,"status":record["status"],
        "strategy":record["strategy"],"submitted_ms":record["submitted_ms"],
        "started_ms":record["started_ms"],"finished_ms":record["finished_ms"],
        "reason":record["reason"],
    }))
}

pub(crate) fn result(c: &Config, task_id: &str) -> Result<Value> {
    let record = load(c, task_id)?;
    Ok(match record["status"].as_str() {
        Some("finished") => record["result"].clone(),
        _ => {
            json!({"task_id":record["task_id"],"status":record["status"],"reason":record["reason"],
            "next_condition":"call backtest_result again after backtest_status reports finished"})
        }
    })
}

/// What one replay job asked to compare: the lane and the session it ran for.
#[derive(Clone, Debug, serde::Deserialize)]
pub(crate) struct RequestedBy {
    pub lane: String,
    #[serde(default)]
    pub session: Option<String>,
}

/// The fields of a replay record the queue and the lane checks read.
#[derive(Clone, Debug, serde::Deserialize)]
pub(crate) struct JobRecord {
    pub status: String,
    #[serde(default)]
    pub requested_by: Option<RequestedBy>,
}

/// The replay jobs `lane` asked for this session that have not finished: a
/// switch of strategy waits for its comparisons. A record that says `queued`
/// or `running` for a job no process here works on is abandoned, never pending.
pub(crate) fn pending(c: &Config, session: chrono::NaiveDate, lane: &str) -> Result<Vec<String>> {
    let directory = root(c)?;
    let items = match fs::read_dir(&directory) {
        Ok(items) => items,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let session = session.to_string();
    let mut pending = Vec::new();
    for item in items {
        let name = item?.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            .filter(|id| id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        else {
            continue;
        };
        let task_id = format!("{PREFIX}{id}");
        let record: JobRecord = serde_json::from_value(load(c, &task_id)?)?;
        let live = matches!(record.status.as_str(), "queued" | "running");
        let ours = record
            .requested_by
            .is_some_and(|by| by.lane == lane && by.session.as_deref() == Some(session.as_str()));
        if live && ours {
            pending.push(task_id);
        }
    }
    pending.sort();
    Ok(pending)
}
