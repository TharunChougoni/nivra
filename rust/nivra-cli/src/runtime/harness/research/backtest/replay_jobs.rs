//! Strategy replays run in the background. `backtest` starts one and answers
//! with its task ID at once; `backtest_status` and `backtest_result` read the
//! job record. A replay over several full sessions takes minutes, longer than
//! a lane turn should wait.
use super::*;
use crate::runtime::strategy_library::Author;
use std::collections::BTreeSet;
use std::sync::{LazyLock, Mutex};

/// Task IDs of strategy replays start with this prefix; bar jobs never do.
const PREFIX: &str = "replay-";

/// The only revision a replay job has; the tools still pass one.
const REVISION: u32 = 1;

/// Jobs running in this process. A record that says `running` for a job not
/// listed here belongs to a process that stopped before it finished.
static RUNNING: LazyLock<Mutex<BTreeSet<String>>> = LazyLock::new(Mutex::default);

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

/// Start a strategy replay in the background and return its task ID.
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
    let path = record_path(c, &task_id)?;
    let record = json!({
        "task_id":task_id,"revision":REVISION,"task_key":args.task_key,"strategy":strategy,
        "status":"running","started_ms":now,"pid":std::process::id(),
    });
    write_record(&path, &record)?;
    RUNNING
        .lock()
        .map_err(|_| "replay_jobs_lock")?
        .insert(task_id.clone());
    let (c, cfg, candidate, args) = (c.clone(), cfg.clone(), candidate.clone(), args.clone());
    let job = task_id.clone();
    let spawned = std::thread::Builder::new()
        .name("strategy-replay".into())
        .spawn(move || {
            yield_cpu();
            let result =
                strategy_backtest(&c, &cfg, &candidate, author, &args, now, &|| false, None)
                    .unwrap_or_else(|error| {
                        not_dispatched(&crate::runtime::failure_code(error.as_ref()))
                    });
            mirror(&c, &cfg, &strategy, &args, &result);
            let mut record = record;
            record["status"] = json!("finished");
            record["finished_ms"] = json!(crate::runtime::millis());
            record["result"] = result;
            let _ = write_record(&path, &record);
            if let Ok(mut running) = RUNNING.lock() {
                running.remove(&job);
            }
        });
    if spawned.is_err() {
        RUNNING
            .lock()
            .map_err(|_| "replay_jobs_lock")?
            .remove(&task_id);
        return Ok(not_dispatched("strategy_replay_worker_unavailable"));
    }
    Ok(json!({
        "status":"pending","task_id":task_id,"revision":REVISION,
        "next_condition":"call backtest_status, then backtest_result once it reports finished"
    }))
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
    let running_here = RUNNING
        .lock()
        .map_err(|_| "replay_jobs_lock")?
        .contains(task_id);
    if record["status"] == "running" && !running_here {
        record["status"] = json!("abandoned");
        record["reason"] = json!("strategy_replay_process_stopped");
    }
    Ok(record)
}

pub(crate) fn status(c: &Config, task_id: &str) -> Result<Value> {
    let record = load(c, task_id)?;
    Ok(json!({
        "task_id":record["task_id"],"revision":REVISION,"status":record["status"],
        "strategy":record["strategy"],"started_ms":record["started_ms"],
        "finished_ms":record["finished_ms"],"reason":record["reason"],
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
