//! Strategy replays run in the background. `backtest` starts one and answers
//! with its task ID at once; `backtest_status` and `backtest_result` read the
//! job record. A replay over several full sessions takes minutes, longer than
//! a lane turn should wait. The host's cash rotation queues a diagnostic
//! comparison the same way; it shares the one compute slot, but runs the
//! comparison path and publishes one batch of leg outcomes instead of a grade.
//!
//! Replays share the research compute slot with every other compute-heavy job.
//! A replay request queues behind the running job instead of trying the slot
//! once: one worker thread per process takes the next queued replay, waits for
//! the slot to free and then runs it. The queue is bounded, and a job queued
//! when its process stops is abandoned, exactly like a running one.
use super::*;
use crate::runtime::file_stamp::FileStamp;
use crate::runtime::strategy_library::Author;
use crate::runtime::workspace::{WorkspaceRoot, research as workspace};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// Task IDs of graded strategy replays start with this prefix; bar jobs never
/// do. A diagnostic comparison has its own, so a reader never mistakes one for
/// the other.
const PREFIX: &str = "replay-";
const COMPARISON_PREFIX: &str = "compare-";

/// Who asks for a comparison: only the host's cash rotation does.
pub(crate) const HOST: &str = "host";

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

/// The work one queued job runs: a graded replay, or a diagnostic comparison.
#[derive(Clone)]
enum Work {
    Backtest {
        candidate: CandidateComputeSettings,
        author: Author,
        args: BacktestArgs,
        strategy: String,
    },
    Compare {
        settings: CandidateStrategySettings,
        plan: Plan,
    },
}

/// One job waiting for the compute slot.
struct Queued {
    c: Config,
    cfg: PlannerConfig,
    work: Work,
    task_id: String,
    path: PathBuf,
    now: i64,
    record: Value,
    /// When the request arrived, so a job that never gets the slot ends
    /// instead of waiting forever.
    queued_at: Instant,
}

/// One accepted replay this process has not finished: queued or running.
struct Live {
    /// The book's job directory, so one book's cap never counts another
    /// book's replays.
    directory: PathBuf,
}

#[derive(Default)]
struct Queue {
    /// Accepted replays that have not started, oldest first.
    waiting: VecDeque<Queued>,
    /// Task ids this process accepted and has not finished.
    live: BTreeMap<String, Live>,
    /// The one worker thread that takes the next replay, if it is up.
    worker: Option<std::thread::JoinHandle<()>>,
}

static QUEUE: LazyLock<(Mutex<Queue>, Condvar)> = LazyLock::new(Default::default);

/// Every comparison record [`comparison_evidence`] last read, by path, so a
/// pass parses only the records written since. A record a pass no longer
/// finds is dropped.
#[derive(Default)]
struct Comparisons {
    records: BTreeMap<PathBuf, Comparison>,
}

/// One record as of its stamp. Only the host's records for the session last
/// asked about keep their body; the directory outlives sessions.
struct Comparison {
    stamp: FileStamp,
    host_session: Option<String>,
    record: Option<Arc<Value>>,
}

static COMPARISONS: Mutex<Comparisons> = Mutex::new(Comparisons {
    records: BTreeMap::new(),
});

/// The 16 lowercase hex digits that follow `prefix` in a job's task ID.
fn job_id<'a>(task_id: &'a str, prefix: &str) -> Option<&'a str> {
    task_id.strip_prefix(prefix).filter(|id| {
        id.len() == 16
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

pub(crate) fn is_replay_job(task_id: &str) -> bool {
    job_id(task_id, PREFIX).is_some()
}

/// Whether this task ID names a diagnostic comparison. Only comparisons carry
/// the diagnostic prefix, so a caller never reads one as a grade.
fn is_comparison_job(task_id: &str) -> bool {
    task_id.starts_with(COMPARISON_PREFIX)
}

fn root(c: &Config) -> Result<PathBuf> {
    Ok(crate::runtime::rollover::root(c)?.join("strategy-replay-jobs"))
}

fn comparison_root(c: &Config) -> Result<PathBuf> {
    Ok(crate::runtime::rollover::root(c)?.join("strategy-comparison-jobs"))
}

fn compare_path(c: &Config, task_id: &str) -> Result<PathBuf> {
    let id = job_id(task_id, COMPARISON_PREFIX).ok_or("candidate_task_unavailable")?;
    Ok(comparison_root(c)?.join(format!("{id}.json")))
}

fn record_path(c: &Config, task_id: &str) -> Result<PathBuf> {
    if is_comparison_job(task_id) {
        return compare_path(c, task_id);
    }
    let id = job_id(task_id, PREFIX).ok_or("candidate_task_unavailable")?;
    Ok(root(c)?.join(format!("{id}.json")))
}

fn write_record(path: &Path, record: &Value) -> Result<()> {
    crate::runtime::rollover::atomic(path, record)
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
    let (lane, session) = requester(&author);
    // The strategy folder exists before the worker can write to it, so the
    // lane can list it while the replay is still queued.
    let kept = WorkspaceRoot::research(c, cfg).and_then(|root| {
        workspace::keep_version(&root, &strategy, args.source.as_bytes(), &args.params)
    });
    let record = json!({
        "task_id":task_id,"revision":REVISION,"task_key":args.task_key,"strategy":strategy,
        "dataset_id":args.dataset_id,
        "requested_by":{"lane":lane,"turn_id":author.turn_id,"session":session},
        "status":"queued","submitted_ms":now,"pid":std::process::id(),
    });
    let queued = Queued {
        c: c.clone(),
        cfg: cfg.clone(),
        work: Work::Backtest {
            candidate: candidate.clone(),
            author,
            args: args.clone(),
            strategy,
        },
        task_id: task_id.clone(),
        path: record_path(c, &task_id)?,
        now,
        record,
        queued_at: Instant::now(),
    };
    match enqueue(&directory, queued)? {
        Ok(ahead) => Ok(json!({
            "status":"pending","task_id":task_id,"revision":REVISION,"queued_ahead":ahead,
            "workspace":workspace::mirrored(kept.map(|_| None)),
            "next_condition":"call backtest_status, then backtest_result once it reports finished"
        })),
        Err(reason) => Ok(not_dispatched(reason)),
    }
}

/// Start a diagnostic comparison behind any job already running and return its
/// task ID. The frozen plan is the whole request: nothing else about the
/// comparison can change once this answers.
pub(crate) fn compare(
    c: &Config,
    cfg: &PlannerConfig,
    settings: &CandidateStrategySettings,
    plan: Plan,
    author: Author,
    now: i64,
) -> Result<Value> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let plan_sha256 = plan.sha256(settings)?;
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let id =
        &digest(format!("{plan_sha256}\0{now}\0{}\0{seq}", std::process::id()).as_bytes())[..16];
    let task_id = format!("{COMPARISON_PREFIX}{id}");
    let directory = comparison_root(c)?;
    let (lane, session) = requester(&author);
    let legs: Vec<Value> = plan.legs.iter().map(|leg| json!(leg.run_id)).collect();
    // The frozen inputs go into the record, so a reader sees which rows and
    // which clock the batch was submitted against.
    let record = json!({
        "task_id":task_id,"revision":REVISION,"job":"comparison",
        "plan_sha256":plan_sha256,"incumbent":plan.incumbent(),"legs":legs,
        "policy_sha256":plan.policy_sha256,
        "data":plan.data,
        "requested_by":{"lane":lane,"turn_id":author.turn_id,"session":session},
        "status":"queued","submitted_ms":now,"submitted_order":seq,"pid":std::process::id(),
    });
    let queued = Queued {
        c: c.clone(),
        cfg: cfg.clone(),
        work: Work::Compare {
            settings: settings.clone(),
            plan,
        },
        task_id: task_id.clone(),
        path: record_path(c, &task_id)?,
        now,
        record,
        queued_at: Instant::now(),
    };
    match enqueue(&directory, queued)? {
        Ok(ahead) => Ok(json!({
            "status":"pending","task_id":task_id,"revision":REVISION,"queued_ahead":ahead,
            "plan_sha256":plan_sha256,"graded":false,"registered":false,
        })),
        Err(reason) => Ok(json!({"status":"not_dispatched","reason":reason,"task_id":task_id})),
    }
}

fn requester(author: &Author) -> (String, Option<String>) {
    (
        author.lane.clone(),
        author.session.map(|day| day.to_string()),
    )
}

/// Take a job's place in the queue and notify the worker. `Err` is a queue this
/// book has already filled, which the caller answers as `not_dispatched`.
fn enqueue(directory: &Path, queued: Queued) -> Result<std::result::Result<usize, &'static str>> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    let task_id = queued.task_id.clone();
    let path = queued.path.clone();
    let (lock, ready) = &*QUEUE;
    let ahead = {
        let mut queue = lock.lock().map_err(|_| "replay_jobs_lock")?;
        let held = queue
            .live
            .values()
            .filter(|live| live.directory == directory)
            .count();
        if held >= MAX_JOBS {
            if matches!(queued.work, Work::Compare { .. }) {
                abandon(&queued, "strategy_replay_queue_full")?;
            }
            return Ok(Err("strategy_replay_queue_full"));
        }
        write_record(&path, &queued.record)?;
        queue.live.insert(
            task_id.clone(),
            Live {
                directory: directory.to_path_buf(),
            },
        );
        let ahead = queue.waiting.len();
        queue.waiting.push_back(queued);
        ahead
    };
    if ensure_worker(lock).is_err() {
        let mut queue = lock.lock().map_err(|_| "replay_jobs_lock")?;
        if let Some(index) = queue.waiting.iter().position(|job| job.task_id == task_id)
            && let Some(queued) = queue.waiting.remove(index)
        {
            queue.live.remove(&task_id);
            abandon(&queued, "strategy_replay_worker_unavailable")?;
        }
        return Ok(Err("strategy_replay_worker_unavailable"));
    }
    ready.notify_one();
    Ok(Ok(ahead))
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

/// The one worker: take the oldest queued job whose compute slot is free, run
/// it, then take the next. A job for a book whose slot is busy never holds up
/// one that can start.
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

/// Expire jobs that waited too long and take the first one the compute slot
/// lets through. The caller holds the queue lock.
fn take_startable(queue: &mut Queue) -> Option<(Queued, AdvisoryLock)> {
    let mut index = 0;
    while index < queue.waiting.len() {
        if queue.waiting[index].queued_at.elapsed() >= SLOT_WAIT {
            let Some(expired) = queue.waiting.remove(index) else {
                break;
            };
            queue.live.remove(&expired.task_id);
            if let Err(error) = abandon(&expired, "research_compute_busy") {
                note_record_failure(&expired, "expired", error.as_ref());
            }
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

/// Run one queued job under the compute slot it now holds and keep its result.
fn run(queued: Queued, slot: AdvisoryLock) {
    yield_cpu();
    let mut record = queued.record.clone();
    record["status"] = json!("running");
    record["started_ms"] = json!(crate::runtime::millis());
    if let Err(error) = write_record(&queued.path, &record) {
        note_record_failure(&queued, "running", error.as_ref());
        finish(&queued.task_id);
        return;
    }
    // A graded replay and a diagnostic comparison share the slot and the tape
    // reader; only the diagnostic path skips grading, holdout and registration.
    let mut result = match &queued.work {
        Work::Backtest {
            candidate,
            author,
            args,
            ..
        } => strategy_backtest(
            &queued.c,
            &queued.cfg,
            candidate,
            author.clone(),
            args,
            queued.now,
            &|| false,
            None,
            Some(&slot),
        )
        .unwrap_or_else(|error| not_dispatched(&crate::runtime::failure_code(error.as_ref()))),
        // A comparison answers with the host's own record whatever happened, so
        // the reader never has to guess whether a batch is complete.
        Work::Compare { settings, plan, .. } => super::comparison::run(
            &queued.c,
            settings,
            plan,
            queued.record["plan_sha256"].as_str().unwrap_or_default(),
            &|| false,
            &slot,
        )
        .unwrap_or_else(|error| {
            super::comparison::refusal(
                plan.incumbent(),
                queued.record["plan_sha256"].as_str().unwrap_or_default(),
                &crate::runtime::failure_code(error.as_ref()),
            )
        }),
    };
    // The slot goes back before the report is written, so the next replay or
    // research job is not held up by this one's bookkeeping.
    drop(slot);
    if let Work::Backtest { args, strategy, .. } = &queued.work {
        result["workspace"] = mirror(&queued.c, &queued.cfg, strategy, args, &result);
    }
    record["status"] = json!("finished");
    record["finished_ms"] = json!(crate::runtime::millis());
    record["result"] = result;
    if let Err(error) = write_record(&queued.path, &record) {
        note_record_failure(&queued, "finished", error.as_ref());
    }
    finish(&queued.task_id);
}

fn note_record_failure(job: &Queued, stage: &str, error: &(dyn std::error::Error + 'static)) {
    crate::runtime::diagnostics::note(
        &job.c.directory,
        crate::runtime::millis(),
        "replay_job_record_failed",
        json!({"task_id":job.task_id,"stage":stage,"reason":crate::runtime::failure_code(error)}),
    );
}

fn finish(task_id: &str) {
    let (lock, _) = &*QUEUE;
    if let Ok(mut queue) = lock.lock() {
        queue.live.remove(task_id);
    }
}

/// A replay that never started: its record says what stopped it and no worker
/// will pick it up.
fn abandon(job: &Queued, reason: &str) -> Result<()> {
    let mut record = job.record.clone();
    record["status"] = json!("finished");
    record["finished_ms"] = json!(crate::runtime::millis());
    record["result"] = match &job.work {
        Work::Compare { plan, .. } => super::comparison::refusal(
            plan.incumbent(),
            record["plan_sha256"].as_str().unwrap_or_default(),
            reason,
        ),
        Work::Backtest { .. } => not_dispatched(reason),
    };
    write_record(&job.path, &record)
}

/// Keep the finished replay in the research workspace beside its source and
/// say where its report went.
fn mirror(
    c: &Config,
    cfg: &PlannerConfig,
    strategy: &str,
    args: &BacktestArgs,
    result: &Value,
) -> Value {
    let replay = workspace::Replay {
        strategy,
        source: args.source.as_bytes(),
        params: &args.params,
        result,
    };
    workspace::mirrored(
        WorkspaceRoot::research(c, cfg).and_then(|root| workspace::record_replay(&root, &replay)),
    )
}

fn load(c: &Config, task_id: &str) -> Result<Value> {
    let mut record = read_record(&record_path(c, task_id)?)?;
    abandon_stopped(task_id, &mut record)?;
    Ok(record)
}

fn read_record(path: &Path) -> Result<Value> {
    let bytes =
        crate::read_bounded(path, 32 * 1024 * 1024).map_err(|_| "candidate_task_unavailable")?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// A record its process left `queued` or `running` is abandoned once no
/// worker in this process holds it.
fn abandon_stopped(task_id: &str, record: &mut Value) -> Result<()> {
    if !matches!(record["status"].as_str(), Some("queued" | "running")) {
        return Ok(());
    }
    let live = {
        let (lock, _) = &*QUEUE;
        lock.lock()
            .map_err(|_| "replay_jobs_lock")?
            .live
            .contains_key(task_id)
    };
    if !live {
        record["status"] = json!("abandoned");
        record["reason"] = json!("strategy_replay_process_stopped");
    }
    Ok(())
}

pub(crate) fn status(c: &Config, task_id: &str) -> Result<Value> {
    let record = load(c, task_id)?;
    let mut answer = json!({
        "task_id":record["task_id"],"revision":REVISION,"status":record["status"],
        "strategy":record["strategy"],"submitted_ms":record["submitted_ms"],
        "started_ms":record["started_ms"],"finished_ms":record["finished_ms"],
        "reason":record["reason"],
    });
    // Only a comparison record carries a job kind; a graded replay's answer
    // stays byte-identical.
    if record["job"].is_string() {
        answer["job"] = record["job"].clone();
    }
    Ok(answer)
}

fn visible_comparison(c: &Config, record: &Value) -> Result<Value> {
    use super::comparison::{Data, Protection};
    let result = &record["result"];
    if result["status"] != "completed" {
        return Ok(result.clone());
    }
    let data: Data = serde_json::from_value(result["data"].clone())
        .map_err(|_| "comparison_summary_malformed")?;
    let protection = Protection::load(c)?;
    let sealed = result
        .get("window")
        .and_then(|window| {
            let from = window.get("from_day")?.as_str()?.parse().ok()?;
            let to = window.get("to_day")?.as_str()?.parse().ok()?;
            Some(protection.refuses_day_range(from, to))
        })
        .unwrap_or_else(|| protection.refuses_sessions(data));
    if let Some(reason) = sealed {
        return Ok(super::comparison::refusal(
            record["incumbent"].as_str().unwrap_or_default(),
            record["plan_sha256"].as_str().unwrap_or_default(),
            reason,
        ));
    }
    Ok(result.clone())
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

/// What the host's comparisons this session say about the strategy that ran:
/// the one still queued or running, else the latest submitted. A record a
/// stopped process left `queued` or `running` is abandoned by the restart rule.
pub(crate) fn comparison_evidence(
    c: &Config,
    session: chrono::NaiveDate,
) -> Result<crate::runtime::strategy_rotation::Evidence> {
    use crate::runtime::strategy_rotation::Evidence;
    let entries = match fs::read_dir(comparison_root(c)?) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Evidence::None),
        Err(error) => return Err(error.into()),
    };
    let session = session.to_string();
    // Taken out while the directory is read, so the lock is never held
    // across file reads; a concurrent reader only misses the cache.
    let mut cache = std::mem::take(&mut *COMPARISONS.lock().map_err(|_| "replay_jobs_lock")?);
    let mut seen = BTreeMap::new();
    let mut latest = None::<((i64, u64), String, PathBuf)>;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let (Some(stem), Some("json")) = (
            path.file_stem().and_then(|stem| stem.to_str()),
            path.extension().and_then(|extension| extension.to_str()),
        ) else {
            continue;
        };
        if stem.len() != 16 || !stem.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let id = format!("{COMPARISON_PREFIX}{stem}");
        let Some(stamp) = FileStamp::of(&path)? else {
            continue;
        };
        let held = cache.records.remove(&path).filter(|held| {
            held.stamp == stamp
                && (held.record.is_some() || held.host_session.as_deref() != Some(&session))
        });
        let comparison = match held {
            Some(held) => held,
            None => {
                let record = read_record(&path)?;
                let host_session = (record["requested_by"]["lane"].as_str() == Some(HOST))
                    .then(|| {
                        record["requested_by"]["session"]
                            .as_str()
                            .map(str::to_owned)
                    })
                    .flatten();
                Comparison {
                    stamp,
                    record: (host_session.as_deref() == Some(&session)).then(|| Arc::new(record)),
                    host_session,
                }
            }
        };
        let record = comparison.record.clone();
        seen.insert(path.clone(), comparison);
        let Some(record) = record else {
            continue;
        };
        let mut status = json!({"status":record["status"]});
        abandon_stopped(&id, &mut status)?;
        if matches!(status["status"].as_str(), Some("queued" | "running")) {
            // The records this pass did not reach stay for the next one.
            seen.append(&mut cache.records);
            *COMPARISONS.lock().map_err(|_| "replay_jobs_lock")? = Comparisons { records: seen };
            return Ok(Evidence::Pending(vec![id]));
        }
        let submitted = (
            record["submitted_ms"].as_i64().unwrap_or(0),
            record["submitted_order"].as_u64().unwrap_or(0),
        );
        if latest
            .as_ref()
            .is_none_or(|(latest_ms, latest_id, _)| (submitted, &id) > (*latest_ms, latest_id))
        {
            latest = Some((submitted, id, path));
        }
    }
    let record = latest.and_then(|(_, id, path)| {
        let mut record = Value::clone(seen[&path].record.as_ref()?);
        Some(abandon_stopped(&id, &mut record).map(|()| record))
    });
    *COMPARISONS.lock().map_err(|_| "replay_jobs_lock")? = Comparisons { records: seen };
    let Some(record) = record.transpose()? else {
        return Ok(Evidence::None);
    };
    let result = if record["status"] == "finished" {
        visible_comparison(c, &record)?
    } else {
        Value::Null
    };
    Ok(
        match (record["status"].as_str(), result["status"].as_str()) {
            (Some("abandoned"), _) => Evidence::Refused("strategy_replay_process_stopped".into()),
            (Some("finished"), Some("not_dispatched")) => Evidence::Refused(
                result["reason"]
                    .as_str()
                    .unwrap_or("comparison_incomplete")
                    .into(),
            ),
            (Some("finished"), Some("completed"))
                if record["plan_sha256"]
                    .as_str()
                    .is_some_and(|hash| Some(hash) == result["plan_sha256"].as_str()) =>
            {
                Evidence::Finished {
                    incumbent: record["incumbent"].as_str().unwrap_or_default().to_owned(),
                    policy_sha256: record["policy_sha256"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    result,
                }
            }
            _ => Evidence::Refused("comparison_incomplete".into()),
        },
    )
}
