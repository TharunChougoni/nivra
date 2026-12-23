//! Lane turns: grants, budgets, journal and the research request loop.
use super::brief::Brief;
use super::client::{Agent, Allowance, TurnOutcome, TurnRequest};
use super::protocol::{NativeTools, SessionRef, TurnStatus, Usage};
use super::requests::Requests;
use super::tools::{LaneHost, autonomous_definitions, lane_definitions};
use super::{AgentSettings, Lane, ModelSpec};
use crate::runtime::autoresearch::coordinator::{SkillVerdict, TurnPlan};
use crate::runtime::file_stamp::{Cached, FileStamp};
use crate::runtime::harness::{Bridge, LaneGrant};
use crate::runtime::lane_queue::{LaneMessage, MessageBody, TransitionReason};
use crate::runtime::planner::{Backend, CallGuard, PlannerConfig};
use crate::runtime::web_tools::Transport;
use crate::runtime::workspace::{self, WorkspaceRoot, WorkspaceScope};
use crate::runtime::{Config, Result, digest, rollover};
use chrono::NaiveDate;
use nivra_core::book::SleeveId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const MAX_SUMMARY_CHARS: usize = 600;
const MAX_REQUESTS_PER_PASS: usize = 4;
const MAX_MEMORY_CHARS: usize = 8_000;

/// What a lane turn's tools read. The controller builds it from its own state;
/// agent-check and tests build it from fixtures.
pub(crate) struct TurnContext {
    /// Frozen evidence the read tools serve.
    pub bundle: Value,
    pub backend: Box<dyn Backend + Send>,
    /// HTTP for the web tools; tests pass a fake so no socket opens.
    pub web: Box<dyn Transport + Send>,
}

/// A turn's usage so far, kept until the turn settles. An entry whose process
/// is gone was cut off by a crash and is charged once.
#[derive(Clone, Serialize, Deserialize)]
struct InFlight {
    lane: String,
    pid: u32,
    usage: Usage,
    /// Planner turns (e.g. night plan on a separate planner model) are kept
    /// out of the research lane's spend and daily cost ceiling.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    plan: bool,
}

/// Keyed by lane name, so a ledger keeps the spend of a lane this build no
/// longer runs.
#[derive(Default, Serialize, Deserialize)]
struct Spend {
    date: String,
    lanes: BTreeMap<String, Usage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plan: Option<Usage>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    in_flight: BTreeMap<String, InFlight>,
}

/// Today's lane spend in `model/agent/usage.json`. The controller's worker
/// and `nivra agent-turn` may both charge it, so every change is a locked
/// read-modify-write.
struct Ledger {
    path: PathBuf,
    date: String,
}

impl Ledger {
    fn new(c: &Config) -> Self {
        Self {
            path: root(c).join("usage.json"),
            date: c.session.to_string(),
        }
    }

    fn read(&self) -> Result<Spend> {
        let spend = match std::fs::read(&self.path) {
            Ok(bytes) => {
                serde_json::from_slice::<Spend>(&bytes).map_err(|_| "agent_usage_corrupt")?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Spend::default(),
            Err(error) => return Err(error.into()),
        };
        Ok(if spend.date == self.date {
            spend
        } else {
            Spend {
                date: self.date.clone(),
                ..Spend::default()
            }
        })
    }

    /// Apply one change under the ledger lock. Crashed turns are charged
    /// first, so no reader sees an allowance that forgot them.
    fn update<T>(&self, change: impl FnOnce(&mut Spend) -> T) -> Result<T> {
        let parent = self.path.parent().ok_or("agent_usage_path")?;
        private_dir(parent)?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(parent.join("usage.lock"))?;
        fs2::FileExt::lock_exclusive(&lock)?;
        let mut spend = self.read()?;
        let crashed: Vec<String> = spend
            .in_flight
            .iter()
            .filter(|(_, turn)| !Path::new(&format!("/proc/{}", turn.pid)).exists())
            .map(|(id, _)| id.clone())
            .collect();
        for id in crashed {
            if let Some(turn) = spend.in_flight.remove(&id) {
                if turn.plan {
                    add(spend.plan.get_or_insert_with(Usage::default), &turn.usage);
                } else {
                    add(spend.lanes.entry(turn.lane).or_default(), &turn.usage);
                }
            }
        }
        let value = change(&mut spend);
        rollover::atomic(&self.path, &serde_json::to_value(&spend)?)?;
        Ok(value)
    }

    fn spent(&self, lane: Lane) -> Result<Usage> {
        self.update(|spend| spend.lanes.get(lane.as_str()).cloned().unwrap_or_default())
    }

    fn checkpoint(&self, turn_id: &str, lane: Lane, usage: &Usage, plan: bool) -> Result<()> {
        self.update(|spend| {
            spend.in_flight.insert(
                turn_id.to_owned(),
                InFlight {
                    lane: lane.as_str().to_owned(),
                    pid: std::process::id(),
                    usage: usage.clone(),
                    plan,
                },
            );
        })
    }

    fn settle(&self, turn_id: &str, lane: Lane, usage: &Usage, plan: bool) -> Result<Usage> {
        self.update(|spend| {
            spend.in_flight.remove(turn_id);
            if plan {
                add(spend.plan.get_or_insert_with(Usage::default), usage);
                spend.lanes.get(lane.as_str()).cloned().unwrap_or_default()
            } else {
                let total = spend.lanes.entry(lane.as_str().to_owned()).or_default();
                add(total, usage);
                total.clone()
            }
        })
    }
}

/// A finished turn.
pub(crate) struct LaneTurn {
    pub outcome: TurnOutcome,
    /// A skill review turn's typed answers.
    pub skill_verdicts: Vec<SkillVerdict>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum TurnScope<'a> {
    Book {
        session: NaiveDate,
    },
    Night {
        night: NaiveDate,
    },
    Review {
        session: NaiveDate,
        review_id: &'a str,
    },
}

pub(crate) struct LaneRunner<'a> {
    pub agent: &'a mut Agent,
    pub settings: &'a AgentSettings,
    pub c: &'a Config,
    pub cfg: &'a PlannerConfig,
    pub clock: &'a (dyn Fn() -> i64 + Send + Sync),
    /// Set while a desk turn waits; a running research or review turn yields.
    pub preempt: Arc<AtomicBool>,
    /// Overrides every lane's model, for offline checks against the fake provider.
    pub model_override: Option<ModelSpec>,
    pub requests: Requests,
    /// The lane job's deadline: no turn runs past it.
    pub deadline_ms: Option<i64>,
    /// What a desk turn's strategy choices are posted with. Without it a
    /// choice is journalled and discarded.
    pub decisions: Option<super::mailbox::DecisionTerms>,
    /// A decision was posted since the owner last looked.
    pub posted: bool,
    sequence: u64,
}

pub(crate) fn private_dir(path: &Path) -> Result<()> {
    Ok(std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?)
}

fn add(total: &mut Usage, usage: &Usage) {
    total.input += usage.input;
    total.output += usage.output;
    total.cache_read += usage.cache_read;
    total.cache_write += usage.cache_write;
    total.cost_usd += usage.cost_usd;
    total.calls += usage.calls;
}

fn bounded(text: &str, max: usize) -> String {
    text.chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .take(max)
        .collect()
}

/// A queued research answer must fit the lane message bounds and stay free of
/// credential-shaped text; anything else is left to the artifact.
pub(crate) fn summary(text: &str) -> String {
    let bounded = bounded(text, MAX_SUMMARY_CHARS);
    if bounded.trim().is_empty() {
        "The research turn returned no text.".into()
    } else if crate::runtime::transcript::redact(&json!(bounded)).as_str() != Some(&bounded) {
        "Research summary withheld; read the artifact.".into()
    } else {
        bounded
    }
}

pub(crate) fn root(c: &Config) -> PathBuf {
    c.directory.join("model").join("agent")
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct ReviewMemory {
    pub session: NaiveDate,
    pub turn_id: String,
    pub text: String,
}

pub(crate) fn sealed_review_source(c: &Config, directory: &Path, session: NaiveDate) -> bool {
    #[derive(Deserialize)]
    struct Report {
        account: String,
        session: NaiveDate,
        broker: String,
        paper_only: bool,
        live_enabled: bool,
        portfolio: Closed,
    }

    #[derive(Deserialize)]
    struct Closed {
        closed: bool,
    }

    let report = crate::read_bounded(&directory.join("report.json"), 16_000_000)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Report>(&bytes).ok());
    report.is_some_and(|report| {
        report.account == c.account
            && report.session == session
            && report.broker == "upstox"
            && report.paper_only
            && !report.live_enabled
            && report.portfolio.closed
    })
}

/// Marker of the session's review turn.
pub(crate) const REVIEW_MARKER: &str = "review-claimed.json";
/// Marker of the session's after-close research turn.
pub(crate) const AFTER_CLOSE_MARKER: &str = "research-after-close.json";

/// Who claimed a once-a-session turn.
#[derive(Deserialize, Serialize)]
struct Claim {
    session: NaiveDate,
    owner: String,
}

/// Claim a once-a-session turn for `owner`. The marker is created durably
/// before the turn starts and names its owner, so a restart never runs the
/// turn for another owner, while the owner's next attempt still runs it.
/// `false` means another owner claimed it.
pub(crate) fn claim(c: &Config, name: &str, owner: &str) -> Result<bool> {
    let directory = root(c);
    private_dir(&directory)?;
    let marker = directory.join(name);
    let mut file = match std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&marker)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let held = crate::read_bounded(&marker, 4_096).map_err(|()| "lane_claim_unreadable")?;
            return Ok(serde_json::from_slice::<Claim>(&held)
                .is_ok_and(|claim| claim.session == c.session && claim.owner == owner));
        }
        Err(error) => return Err(error.into()),
    };
    serde_json::to_writer(
        &mut file,
        &Claim {
            session: c.session,
            owner: owner.to_owned(),
        },
    )?;
    file.sync_all()?;
    std::fs::File::open(&directory)?.sync_all()?;
    Ok(true)
}

fn read_memory(c: &Config, directory: &Path, session: NaiveDate) -> Option<ReviewMemory> {
    let path = directory.join("model/agent/memory.json");
    let bytes = crate::read_bounded(&path, 64_000).ok()?;
    let mut memory: ReviewMemory = serde_json::from_slice(&bytes).ok()?;
    if memory.session != session
        || !memory.turn_id.starts_with("review-")
        || !super::super::model_history::valid_id(&memory.turn_id)
        || !sealed_review_source(c, directory, session)
    {
        return None;
    }
    let safe = crate::runtime::transcript::redact(&json!(bounded(&memory.text, MAX_MEMORY_CHARS)));
    memory.text = safe.as_str()?.to_owned();
    (!memory.text.trim().is_empty()).then_some(memory)
}

pub(crate) fn memory(c: &Config, lane: Lane) -> Option<ReviewMemory> {
    if lane == Lane::Research
        && let Some(memory) = read_memory(c, &c.directory, c.session)
    {
        return Some(memory);
    }
    let prior = c.previous_session;
    if prior >= c.session {
        return None;
    }
    let directory = rollover::root(c).ok()?.join(prior.to_string());
    read_memory(c, &directory, prior)
}

fn model_id(model: &ModelSpec) -> String {
    format!("{}/{}", model.provider, model.id)
        .chars()
        .take(128)
        .collect()
}

impl<'a> LaneRunner<'a> {
    pub(crate) fn new(
        agent: &'a mut Agent,
        settings: &'a AgentSettings,
        c: &'a Config,
        cfg: &'a PlannerConfig,
        clock: &'a (dyn Fn() -> i64 + Send + Sync),
    ) -> Self {
        Self {
            agent,
            settings,
            c,
            cfg,
            clock,
            preempt: Arc::new(AtomicBool::new(false)),
            model_override: None,
            requests: Requests::new(c, &settings.triggers().research),
            deadline_ms: None,
            decisions: None,
            posted: false,
            sequence: 0,
        }
    }

    fn root(&self) -> PathBuf {
        root(self.c)
    }

    /// pi's coding tools for a research turn, in the research workspace, which
    /// is created first. `None` on every other lane and without a workspace.
    fn native_tools(&self, lane: Lane) -> Result<Option<NativeTools>> {
        let Some(settings) = self.cfg.workspace.as_ref().filter(|w| w.enabled) else {
            return Ok(None);
        };
        if lane != Lane::Research {
            return Ok(None);
        }
        let root = workspace::ensure(&WorkspaceRoot::research(self.c, self.cfg)?, settings)?;
        Ok(Some(NativeTools {
            cwd: root.to_string_lossy().into_owned(),
        }))
    }

    /// The workspace `skills/` pi discovers for a lane: research and desk
    /// read the persistent research workspace, review its book's. Research can
    /// write anywhere in its workspace, so `skills/` is first reset to the
    /// approved revisions; when that fails the turn runs on shipped skills only.
    fn skills_dir(&self, lane: Lane) -> Result<Option<String>> {
        let Some(settings) = self.cfg.workspace.as_ref().filter(|w| w.enabled) else {
            return Ok(None);
        };
        let root = match lane {
            Lane::Research | Lane::Desk => {
                let root = WorkspaceRoot::research(self.c, self.cfg)?;
                if let Err(error) =
                    crate::runtime::autoresearch::restore_skills(self.c, root.path())
                {
                    eprintln!(
                        "agent_workspace_skills_unavailable lane={} code={}",
                        lane.as_str(),
                        crate::runtime::failure_code(error.as_ref())
                    );
                    return Ok(None);
                }
                root
            }
            Lane::Review => WorkspaceRoot::book(&self.c.directory, settings)?,
        };
        Ok(Some(
            root.path().join("skills").to_string_lossy().into_owned(),
        ))
    }

    fn journal(&self, line: &Value) -> Result<()> {
        private_dir(&self.root())?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(self.root().join("turns.ndjson"))?;
        writeln!(file, "{line}")?;
        Ok(file.sync_all()?)
    }

    fn next_id(&mut self, lane: Lane) -> String {
        self.sequence += 1;
        format!(
            "{}-{}-{}-{}",
            lane.as_str(),
            (self.clock)(),
            std::process::id(),
            self.sequence
        )
    }

    fn model(&self, lane: Lane) -> Result<ModelSpec> {
        Ok(self
            .model_override
            .clone()
            .unwrap_or(self.settings.lane(lane)?.model.clone()))
    }

    /// Run one lane turn. The lane grants its tools' authority; usage is
    /// charged to the lane's daily allowance as pi reports it.
    pub(crate) fn turn(
        &mut self,
        lane: Lane,
        trigger: Value,
        brief: Value,
        context: &mut TurnContext,
    ) -> Result<LaneTurn> {
        let id = self.next_id(lane);
        self.turn_as(id, lane, trigger, brief, context, None, None)
    }

    /// One autonomous research-loop turn: only the step's tools, the step's
    /// per-turn allowance, a pi session per research day under the research
    /// root. The lane's own daily allowance still caps it on the book's day.
    pub(crate) fn autonomous_turn(
        &mut self,
        plan: &TurnPlan,
        context: &mut TurnContext,
    ) -> Result<LaneTurn> {
        let id = format!("auto-{}", self.next_id(plan.lane));
        let trigger = json!({"kind":"autoresearch","step":plan.kind});
        let brief = json!(crate::runtime::autoresearch::coordinator::render_prompt(
            &plan.brief
        ));
        self.turn_as(id, plan.lane, trigger, brief, context, None, Some(plan))
    }

    #[allow(clippy::too_many_arguments)]
    fn turn_as(
        &mut self,
        id: String,
        lane: Lane,
        trigger: Value,
        brief: Value,
        context: &mut TurnContext,
        research_request: Option<&LaneMessage>,
        auto: Option<&TurnPlan>,
    ) -> Result<LaneTurn> {
        let now = (self.clock)();
        let lane_settings = self.settings.lane(lane)?.clone();
        let ledger = Ledger::new(self.c);
        let lane_spent = ledger.spent(lane)?;
        let model = match auto.and_then(|plan| plan.model.clone()) {
            Some(model) => model,
            None => self.model(lane)?,
        };
        let left_ms = match self.deadline_ms {
            Some(deadline) if deadline <= now => {
                let error = "lane_job_deadline_passed";
                self.journal(
                    &json!({"turn_id":id,"lane":lane,"role":lane.role(),"trigger":trigger,
                    "at_ms":now,"status":"refused","error":error}),
                )?;
                return Err(error.into());
            }
            Some(deadline) => u64::try_from(deadline - now).unwrap_or(u64::MAX),
            None => u64::MAX,
        };
        let mut allowance = Allowance {
            calls: lane_settings.daily_calls,
            cost_usd: lane_settings.daily_cost_usd,
            max_tool_calls: lane_settings.max_tool_calls,
            timeout: Duration::from_millis(lane_settings.turn_timeout_ms.min(left_ms)),
        };
        let is_plan =
            auto.is_some_and(|plan| plan.kind == crate::runtime::autoresearch::TurnKind::Plan);
        let spent = match auto {
            None => lane_spent,
            Some(plan) => {
                // Planner turns run on their own model and are accounted apart
                // from the research lane's daily budget. Other autonomous turns
                // are still capped by the book's lane ceiling on its own day.
                let same_day = !is_plan && nivra_core::time::ist_date(now) == self.c.session;
                let (calls_left, usd_left) = if same_day {
                    (
                        lane_settings.daily_calls.saturating_sub(lane_spent.calls),
                        (lane_settings.daily_cost_usd - lane_spent.cost_usd).max(0.0),
                    )
                } else {
                    (u64::MAX, f64::INFINITY)
                };
                allowance = Allowance {
                    calls: plan.calls.min(calls_left),
                    cost_usd: plan.cost_usd.min(usd_left),
                    max_tool_calls: plan.max_tool_calls.min(lane_settings.max_tool_calls),
                    timeout: Duration::from_millis(
                        plan.timeout_ms
                            .min(lane_settings.turn_timeout_ms)
                            .min(left_ms),
                    ),
                };
                Usage::default()
            }
        };
        let guard = CallGuard {
            book: self.c,
            policy: self.cfg,
            clock: self.clock,
        };
        let archive = self.root().join("turns").join(&id);
        let checkpoints = Ledger::new(self.c);
        let reservation_checkpoint = auto.and_then(|plan| {
            let key = plan.reservation_key.clone()?;
            let root = crate::runtime::autoresearch::research_root(self.c).ok()?;
            Some((root, key))
        });
        let (turn_id, model_id) = (id.clone(), model_id(&model));
        let requests_served =
            lane == Lane::Desk && self.settings.lanes.contains_key(&Lane::Research);
        let skills_root = self.settings.skills_root();
        let mut host = LaneHost {
            lane,
            clock: self.clock,
            bridge: Bridge::new(
                self.c,
                self.cfg,
                &context.bundle,
                context.backend.as_mut(),
                &guard,
                &archive,
                &id,
                LaneGrant {
                    workspace: match lane {
                        Lane::Research => WorkspaceScope::ResearchSandbox,
                        // Desk reads the reference strategies and notes.
                        Lane::Desk => WorkspaceScope::Research,
                        Lane::Review => WorkspaceScope::Decision,
                    },
                    model_id: &model_id,
                    lane,
                    requests: &self.requests,
                    preempt: &self.preempt,
                    autoresearch: auto.map(|plan| plan.grant),
                    skills: skills_root.as_deref(),
                },
                context.web.as_mut(),
            )?,
            scope: self.decisions.as_ref().map(|terms| terms.trigger.as_str()),
            selections: BTreeMap::new(),
            autonomous: auto.map(|plan| plan.kind),
            skill_verdicts: Vec::new(),
            on_usage: Some(Box::new(move |usage: &Usage| {
                // A failed checkpoint only loses crash accounting; the turn's
                // final usage is still charged when it settles.
                let _ = checkpoints.checkpoint(&turn_id, lane, usage, is_plan);
                if let Some((root, key)) = &reservation_checkpoint
                    && let Ok(mut store) = nivra_store::research_memory::Store::open(root)
                {
                    let _ = store.checkpoint_turn(
                        key,
                        usage.calls,
                        nivra_core::autoresearch::usd_micros(usage.cost_usd),
                    );
                }
            })),
        };
        let session = match auto {
            // One pi session per research night, outside every book, so a night
            // crossing midnight never shares a directory with the next evening.
            Some(plan) => {
                let night = plan.grant.night.to_string();
                // The planner keeps its own short session, so its model never
                // reads the goal turns' long history.
                let folder = match plan.kind {
                    crate::runtime::autoresearch::TurnKind::Plan => "plan",
                    _ => lane.as_str(),
                };
                let dir = crate::runtime::autoresearch::research_root(self.c)?
                    .join("pi")
                    .join(folder)
                    .join(&night);
                (night, dir)
            }
            None => (
                self.c.session.to_string(),
                self.root().join("pi").join(lane.as_str()),
            ),
        };
        let native_tools = if is_plan {
            None
        } else {
            self.native_tools(lane)?
        };
        let request = TurnRequest {
            id: id.clone(),
            lane,
            session: SessionRef {
                date: session.0,
                dir: session.1.to_string_lossy().into_owned(),
                skills_dir: self.skills_dir(lane)?,
            },
            model,
            // The offline fake answers every turn; it never needs a fallback.
            fallback: match (
                &self.model_override,
                auto.and_then(|plan| plan.model.as_ref()),
            ) {
                (None, None) => lane_settings.fallback.clone(),
                _ => None,
            },
            trigger: trigger.clone(),
            brief,
            tools: match auto {
                Some(plan) => autonomous_definitions(self.cfg, plan.kind)?,
                None => {
                    lane_definitions(self.cfg, lane, requests_served, self.decisions.is_some())?
                }
            },
            native_tools,
            compact_at_tokens: lane_settings.compact_at_tokens,
        };
        let preempt = self.preempt.clone();
        let result = self
            .agent
            .run_turn(now, &request, &mut host, &spent, allowance, &|| {
                preempt.load(Ordering::Acquire)
            });
        let selections = std::mem::take(&mut host.selections);
        let skill_verdicts = std::mem::take(&mut host.skill_verdicts);
        drop(host);
        let scope = match (lane, auto.map(|plan| plan.grant.night)) {
            (Lane::Review, _) => TurnScope::Review {
                session: self.c.session,
                review_id: &id,
            },
            (_, Some(night)) => TurnScope::Night { night },
            _ => TurnScope::Book {
                session: self.c.session,
            },
        };
        let cutoff = auto
            .map(|plan| plan.cutoff_ms)
            .or_else(|| trigger["cutoff_ms"].as_i64());
        let mut outcome = match result {
            Ok(outcome) => outcome,
            Err(error) => {
                self.journal(
                    &json!({"turn_id":id,"lane":lane,"role":lane.role(),"trigger":trigger,"at_ms":now,
                    "scope":scope,"cutoff_ms":cutoff,"status":"refused","error":error.to_string()}),
                )?;
                return Err(error);
            }
        };
        let total = ledger.settle(&id, lane, &outcome.usage, is_plan)?;
        let budget_left = match auto {
            Some(plan) => plan.day_budget.map(|budget| {
                let usd = budget
                    .usd_micros
                    .saturating_sub(nivra_core::autoresearch::usd_micros(outcome.usage.cost_usd))
                    .max(0) as f64
                    / 1_000_000.0;
                json!({"calls_left":budget.calls.saturating_sub(outcome.usage.calls),
                    "cost_left_usd":usd,"basis":"research_day"})
            }),
            None => Some(json!({
                "calls_left":lane_settings.daily_calls.saturating_sub(total.calls),
                "cost_left_usd":(lane_settings.daily_cost_usd - total.cost_usd).max(0.0),
                "basis":"lane_day"
            })),
        };
        // A strategy choice reaches the book only after the turn that made
        // it completed ok, as a pending decision the controller applies or
        // refuses at the top of a pass. A failed, aborted or cut-off turn
        // leaves the running strategy alone and journals what it wanted.
        let turn_status = outcome.status;
        let applied = selections
            .into_iter()
            .map(|((sleeve, slot), selection)| {
                let strategy_id = selection.strategy_id.clone();
                let previous = selection.previous.clone();
                let discarded = |reason: &str| {
                    json!({
                        "status":"discarded","slot":slot,"strategy_id":strategy_id,"previous":previous,
                        "turn_status":turn_status,"reason":reason
                    })
                };
                if turn_status != TurnStatus::Ok {
                    return (sleeve, discarded("turn_not_ok"));
                }
                let Some(terms) = self.decisions.as_ref() else {
                    return (sleeve, discarded("desk_decision_terms_missing"));
                };
                let line = match super::mailbox::post(
                    self.c,
                    terms,
                    &id,
                    (sleeve, slot),
                    &selection,
                    (self.clock)(),
                ) {
                    Ok(decision) => {
                        self.posted = true;
                        json!({
                            "status":"pending","slot":slot,"strategy_id":strategy_id,"previous":previous,
                            "decision_id":decision.id,"valid_until_ms":decision.valid_until_ms
                        })
                    }
                    Err(error) => {
                        let code = crate::runtime::harness::failure_reason(error.as_ref());
                        outcome.status = TurnStatus::Error;
                        outcome.error = Some("agent_strategy_select_post_failed".into());
                        json!({
                            "status":"failed","slot":slot,"strategy_id":strategy_id,"previous":previous,
                            "error":code,"turn_error":"agent_strategy_select_post_failed"
                        })
                    }
                };
                (sleeve, line)
            })
            .collect::<Vec<_>>();
        let mut events = Vec::new();
        for event in &outcome.events {
            events.extend_from_slice(
                serde_json::to_string(&crate::runtime::transcript::redact(event))?.as_bytes(),
            );
            events.push(b'\n');
        }
        private_dir(&archive)?;
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(archive.join("events.ndjson"))?
            .write_all(&events)?;
        if let Some(request) = research_request
            && outcome.status == TurnStatus::Ok
            && self
                .requests
                .answer(
                    request,
                    &id,
                    &outcome.text,
                    &json!(outcome.usage),
                    (self.clock)(),
                )
                .is_err()
        {
            outcome.status = TurnStatus::Error;
            outcome.error = Some("agent_research_answer_failed".into());
        }
        let mut line = json!({
            "turn_id":id,"lane":lane,"role":lane.role(),"trigger":trigger,"at_ms":now,
            "scope":scope,"cutoff_ms":cutoff,"budget_left":budget_left,
            "status":outcome.status,"error":outcome.error,"model":outcome.model,"provider":outcome.provider,
            "usage":outcome.usage,"session_file":outcome.session_file,"prompt_sha256":outcome.prompt_sha256,
            "tool_calls":outcome.tool_calls,"elapsed_ms":outcome.elapsed_ms,
            "restarts":self.agent.restarts(),"text_sha256":digest(outcome.text.as_bytes())
        });
        for (sleeve, applied) in applied {
            let key = match sleeve {
                SleeveId::CashIntraday => "selection",
                SleeveId::Options => "options_selection",
                SleeveId::CashSwing => "swing_selection",
            };
            line[key] = applied;
        }
        if let Some(fallback) = &outcome.fallback {
            line["fallback"] = json!(fallback);
            eprintln!(
                "agent_fallback turn={id} lane={} from={}/{} to={}/{} reason={}",
                lane.as_str(),
                fallback.from.provider,
                fallback.from.id,
                fallback.to.provider,
                fallback.to.id,
                json!(fallback.reason).as_str().unwrap_or_default(),
            );
        }
        let (line, findings) = crate::runtime::transcript::redact_with_findings(&line);
        crate::runtime::diagnostics::secret_guard(
            &self.c.directory,
            now,
            "turn_journal",
            "redacted",
            Some(&id),
            &findings,
        );
        self.journal(&line)?;
        Ok(LaneTurn {
            outcome,
            skill_verdicts,
        })
    }

    /// A desk turn. Its brief carries undelivered research answers; they
    /// are marked delivered once the turn completed.
    pub(crate) fn desk(
        &mut self,
        trigger: Value,
        mut brief: Brief,
        context: &mut TurnContext,
    ) -> Result<LaneTurn> {
        let now = (self.clock)();
        let updates = if self.settings.lanes.contains_key(&Lane::Research) {
            self.requests.updates(now)?
        } else {
            Vec::new()
        };
        brief.research_updates = updates
            .iter()
            .map(crate::runtime::lane_queue::update_fact)
            .collect();
        let turn = self.turn(Lane::Desk, trigger, json!(brief.render()?), context)?;
        if turn.outcome.status == TurnStatus::Ok {
            let ids: Vec<String> = updates.into_iter().map(|update| update.id).collect();
            self.requests
                .mark_delivered(&ids, &turn.outcome.id, (self.clock)())?;
        }
        Ok(turn)
    }

    /// Answer queued research requests, one research turn each. A finished
    /// turn posts its answer for the next desk brief. A turn the agent's
    /// crash or a shutdown cut off puts its request back in the queue; any
    /// other ending fails it. Requests a crashed pass left running are
    /// queued again first.
    pub(crate) fn research_requests(
        &mut self,
        trigger: &Value,
        brief: &Brief,
        context: &mut TurnContext,
    ) -> Result<Vec<LaneTurn>> {
        let now = (self.clock)();
        self.requests.recover(now)?;
        let queued = self.requests.queued(now, MAX_REQUESTS_PER_PASS)?;
        let mut turns = Vec::new();
        for request in queued {
            if self.preempt.load(Ordering::Acquire) {
                break;
            }
            let MessageBody::ResearchRequest { question, refs } = &request.body else {
                continue;
            };
            let id = self.next_id(Lane::Research);
            if !self.requests.claim(&request.id, &id, (self.clock)())? {
                continue;
            }
            let mut brief = brief.clone();
            brief.task =
                json!({"kind":"request","request_id":request.id,"question":question,"refs":refs});
            let turn = brief.render().and_then(|text| {
                self.turn_as(
                    id,
                    Lane::Research,
                    trigger.clone(),
                    json!(text),
                    context,
                    Some(&request),
                    None,
                )
            });
            let at = (self.clock)();
            match turn {
                Ok(turn) => {
                    if turn.outcome.status != TurnStatus::Ok {
                        let error = turn.outcome.error.as_deref().unwrap_or("turn_not_ok");
                        let reason = if super::client::interrupted(error) {
                            self.requests
                                .interrupt(&request.id, Some(&turn.outcome.id), at)?
                        } else {
                            let reason = TransitionReason::TurnFailed;
                            self.requests
                                .fail(&request.id, reason, Some(&turn.outcome.id), at)?
                                .then_some(reason)
                        };
                        // Ties the aborted turn to the request's durable queue outcome.
                        crate::runtime::diagnostics::note(
                            &self.c.directory,
                            at,
                            "research_request_failed",
                            json!({"turn_id":turn.outcome.id,"request_id":request.id,
                                "turn_error":crate::runtime::diagnostics::code(error),
                                "queue_state":match reason {
                                Some(TransitionReason::Interrupted) => "queued",
                                Some(_) => "failed",
                                None => "unchanged",
                            },
                                "queue_reason":reason.map(TransitionReason::as_str)}),
                        );
                    }
                    turns.push(turn);
                }
                Err(error) => {
                    if super::client::interrupted(&error.to_string()) {
                        self.requests.interrupt(&request.id, None, at)?;
                    } else {
                        self.requests
                            .fail(&request.id, TransitionReason::TurnFailed, None, at)?;
                    }
                    return if turns.is_empty() {
                        Err(error)
                    } else {
                        Ok(turns)
                    };
                }
            }
        }
        Ok(turns)
    }

    /// A review turn after the seal. Its text becomes the memory the next
    /// session's briefs carry.
    pub(crate) fn review(
        &mut self,
        trigger: Value,
        brief: &Brief,
        context: &mut TurnContext,
    ) -> Result<LaneTurn> {
        let turn = self.turn(Lane::Review, trigger, json!(brief.render()?), context)?;
        if turn.outcome.status == TurnStatus::Ok && !turn.outcome.text.trim().is_empty() {
            let (text, findings) = crate::runtime::transcript::redact_with_findings(&json!(
                bounded(&turn.outcome.text, MAX_MEMORY_CHARS)
            ));
            crate::runtime::diagnostics::secret_guard(
                &self.c.directory,
                (self.clock)(),
                "review_memory",
                "redacted",
                Some(&turn.outcome.id),
                &findings,
            );
            rollover::atomic(
                &self.root().join("memory.json"),
                &json!({"session":self.c.session.to_string(),"turn_id":turn.outcome.id,"text":text}),
            )?;
        }
        Ok(turn)
    }
}

/// Today's spend per lane for the controller's budget reads, counting turns
/// still in flight. Read only.
pub(crate) fn spend(c: &Config) -> BTreeMap<String, Usage> {
    read_spend(c).unwrap_or_default()
}

/// [`read_spend`] for reads on every pass: `usage.json` is parsed again only
/// after it changes or the session does.
#[derive(Default)]
pub(crate) struct SpendReader(Cached<(NaiveDate, Option<FileStamp>), Option<LaneSpend>>);

type LaneSpend = BTreeMap<String, Usage>;

impl SpendReader {
    pub(crate) fn read(&mut self, c: &Config) -> Option<LaneSpend> {
        let key = FileStamp::of(&Ledger::new(c).path)
            .ok()
            .map(|stamp| (c.session, stamp));
        self.0.get(key, || read_spend(c).ok())
    }
}

pub(crate) fn read_spend(c: &Config) -> Result<BTreeMap<String, Usage>> {
    let mut spend = Ledger::new(c).read()?;
    for turn in spend.in_flight.into_values() {
        if !turn.plan {
            add(spend.lanes.entry(turn.lane).or_default(), &turn.usage);
        }
    }
    Ok(spend.lanes)
}

/// The fields of one `turns.ndjson` line that readiness reports as evidence.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct JournaledTurn {
    pub turn_id: String,
    pub lane: String,
    pub at_ms: i64,
    /// `ok`, `error`, `aborted`, or `refused` when the turn never ran.
    pub status: String,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub fallback: Option<super::protocol::Fallback>,
}

const MAX_TURN_JOURNAL_BYTES: u64 = 16_000_000;

/// Each lane's latest journaled turn this session. The journal is appended in
/// turn order, so the last line per lane wins. A missing journal holds no
/// turns; an unreadable or malformed one is an error, never an empty map. A
/// final line without its newline is a write a crash cut off and is not
/// evidence.
pub(crate) fn latest_turns(c: &Config) -> Result<BTreeMap<String, JournaledTurn>> {
    let path = root(c).join("turns.ndjson");
    let bytes = match crate::read_bounded(&path, MAX_TURN_JOURNAL_BYTES) {
        Ok(bytes) => bytes,
        Err(_) if !path.exists() => return Ok(BTreeMap::new()),
        Err(_) => return Err("agent_turns_unreadable".into()),
    };
    let mut latest = BTreeMap::new();
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        if !line.ends_with(b"\n") {
            break;
        }
        let turn: JournaledTurn =
            serde_json::from_slice(line).map_err(|_| "agent_turns_unreadable")?;
        let day = nivra_core::time::ist_date_opt(turn.at_ms);
        if day == Some(c.session) {
            latest.insert(turn.lane.clone(), turn);
        }
    }
    Ok(latest)
}
