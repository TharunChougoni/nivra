//! One durable transition per step: finish the unfinished experiment, review
//! skill drafts, or run the next goal turn. The controller and the off-hours
//! timer call the same step under the same SQLite lease.
use super::funnel;
use super::jobs;
use super::skills;
use super::{AutoGrant, AutoresearchSettings, LEASE, TurnKind, enabled, open};
use crate::runtime::agent::{Lane, ModelSpec};
use crate::runtime::file_stamp::{Cached, FileStamp};
use crate::runtime::planner::PlannerConfig;
use crate::runtime::workspace::{self, WorkspaceRoot};
use crate::runtime::{Config, Result};
use chrono::NaiveDate;
use nivra_core::autoresearch::{Slot, Stage, slot, usd_micros, window};
use nivra_core::time::{ist_date, ist_midnight_ms, ist_minute};
use nivra_store::research_memory::{Attempt, Campaign, Experiment, FunnelCount, Outcome, Store};
use serde::Serialize;
use serde_json::{Value, json};

const REVIEW_TASK: &str = "Review each learned skill draft below for the research lane. Approve a reproducible procedure supported by findings from at least two distinct experiments that uses only research tools. Reject a performance claim dressed as a procedure, a draft that conflicts with recorded evidence, or one that asks for tools research does not have. Call skill_verdict once per draft with its name and digest.";
const GOAL_TASK: &str = "You are running in ambitious continuous goal-driven hill-climbing mode across three isolated sleeves at 0 brokerage with statutory NSE taxes: (1) Nifty Options 3-Slot Intraday (`strategy_actions_luau_v1` via `option_backtest` on `nifty_options_minute` 2021-2026 and out-of-sample `nifty_options_minute_2017` 2017-2020, explicitly targeting ALL THREE session slots: `open` 09:20-10:30 flatten 10:45, `midday` 10:45-13:00 flatten 13:15, and `afternoon` 13:15-14:55 flatten 15:15, requiring positive after-cost P&L on BOTH `normal_spread` and `double_spread`), (2) Cash Intraday 1m MIS (`archive_bars_luau_v1` via `minute_backtest` over up to 90 days of one-minute NSE_EQ bars, 0 buy STT, 2.5 bps sell STT, Rs 0 DP), and (3) Cash Swing CNC Daily (`archive_bars_luau_v1` via `backtest`, stage `bars`, 10-year `nse_daily` folds under 80% same-day CNC sale credit and sells-first ordering; use `yearly` and `worst_drawdown` diagnostics to aim each mutation at the weakest years). Prioritize filling any Options session slot with 0 accepted strategies first, then hill-climb every track using the full overnight window and trial budget. Actively search the web for novel quantitative papers, arXiv q-fin ideas, Quantpedia/GitHub strategies, and NSE/Nifty microstructure mechanisms. Verify every draft with `nivra strategy-check`, record hypotheses (`idea_record`) and learnings (`finding_record`), maintain `notes/hillclimb-leaderboard.md`, and pivot to fresh families whenever a branch plateaus.";
/// The plan turn's task. The prompt lives beside the lane prompts.
const PLAN_TASK: &str = include_str!("../../../../../agent/prompts/tasks/autoresearch_plan.md");
/// The longest night plan the goal brief carries.
const MAX_PLAN_CHARS: usize = 16_000;
/// Maximum trading sessions before `last_sealed` to fall back when the latest
/// sealed session's daily bars are not archived yet.
pub(crate) const MAX_TAPE_LOOKBACK_SESSIONS: usize = 5;

const MODEL_UNAVAILABLE: &str = "research_model_unavailable";

/// One turn the step asks for.
pub(crate) struct TurnPlan {
    pub lane: Lane,
    pub kind: TurnKind,
    pub brief: Value,
    pub grant: AutoGrant,
    pub campaign_id: Option<i64>,
    pub cutoff_ms: i64,
    pub day_budget: Option<ResearchDayBudget>,
    pub calls: u64,
    pub cost_usd: f64,
    pub max_tool_calls: usize,
    pub timeout_ms: u64,
    /// The model this turn runs on instead of the lane's own, with no
    /// fallback: the plan step's stronger planner.
    pub model: Option<ModelSpec>,
}

#[derive(Clone, Copy)]
pub(crate) struct ResearchDayBudget {
    pub calls: u64,
    pub usd_micros: i64,
}

/// The review lane's typed answer for one draft.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, Serialize)]
pub(crate) struct SkillVerdict {
    pub name: String,
    pub digest: String,
    pub approve: bool,
    pub reason: String,
    #[serde(default)]
    pub finding_ids: Vec<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TurnResult {
    Ok,
    /// The turn ended early after the model started work, or was stopped.
    Failed,
    /// The turn ended in error before the model used a tool: exhausted quota,
    /// refused credentials or an unreachable provider.
    Unanswered,
}

/// How a turn ended, as far as the loop's budget and records care.
pub(crate) struct TurnEnd {
    pub result: TurnResult,
    pub calls: u64,
    pub cost_usd: f64,
    pub skill_verdicts: Vec<SkillVerdict>,
    /// The turn's final answer.
    pub text: String,
}

/// Runs one autonomous lane turn. The controller and the timer run it on
/// the pi agent; tests script the agent.
pub(crate) trait Turns {
    fn run(&mut self, plan: &TurnPlan) -> Result<TurnEnd>;
}

pub(crate) struct Step<'a> {
    pub c: &'a Config,
    pub cfg: &'a PlannerConfig,
    /// The entry point and process holding the lease, e.g. `controller:123`.
    pub owner: &'a str,
    pub clock: &'a dyn Fn() -> i64,
    pub turns: &'a mut dyn Turns,
    /// Set when a trading lane turn or host pressure needs the machine.
    pub stop: &'a dyn Fn() -> bool,
    /// Whether the archive covers a closed session's bars.
    pub tape: &'a mut dyn FnMut(NaiveDate) -> Result<bool>,
    pub trading_today: bool,
    pub sealed_today: bool,
    /// The newest sealed session: a new campaign ends on it.
    pub last_sealed: NaiveDate,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct StepReport {
    /// `disabled`, `waiting` or what the step did.
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Structured detail for a reason code, so a waiting loop names the days it
    /// is missing instead of only reporting the code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason_detail: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tape_state: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tape_session: Option<NaiveDate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub experiment_id: Option<i64>,
    /// When the caller should step again.
    pub next_step_ms: i64,
}

impl StepReport {
    pub(crate) fn progressed(&self) -> bool {
        !matches!(self.state, "disabled" | "waiting")
    }
}

fn pid_alive(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

/// Advance the loop by one transition and publish its state.
pub(crate) fn step(s: &mut Step<'_>) -> Result<StepReport> {
    let now = (s.clock)();
    let Some(settings) = enabled(s.cfg) else {
        return Ok(StepReport {
            state: "disabled",
            reason: None,
            reason_detail: None,
            tape_state: None,
            tape_session: None,
            experiment_id: None,
            next_step_ms: i64::MAX,
        });
    };
    settings.validate()?;
    let mut store = open(s.c)?;
    let report = match leased(s, settings, &mut store, now) {
        Ok(report) => report,
        Err(error) => StepReport {
            state: "waiting",
            reason: Some(crate::runtime::harness::failure_reason(error.as_ref())),
            reason_detail: error
                .downcast_ref::<super::jobs::CoverageGap>()
                .map(super::jobs::CoverageGap::detail),
            tape_state: None,
            tape_session: None,
            experiment_id: None,
            next_step_ms: now.saturating_add(settings.idle_poll_ms),
        },
    };
    // The durable wait the last step published: how many eligible nights the
    // loop has waited through without advancing.
    let previous = store.loop_state()?;
    let wait = super::stall::observe(
        stored_wait(previous.as_ref())?.as_ref(),
        s.last_sealed,
        super::stall::previous_night(s.c, s.last_sealed),
        &report,
    );
    let mut state = json!({"at_ms":now,"owner":s.owner,"report":report});
    if let Some(wait) = wait.as_ref() {
        state["stall"] = serde_json::to_value(wait)?;
    }
    // Report the wait from the step itself, so the controller and the off-hours
    // timer both reach the same durable incident whichever one ran it, and a
    // wait is reported before any later step can clear it. The step only
    // queues: the controller's sender and the timer's tick deliver from the
    // outbox, so a slow receiver never holds a research turn. A notice the
    // store refuses stays in this state until it is queued, so progress cannot
    // lose a report the operator has not received.
    let (held, failures) = super::stall::settle(
        super::stall::due(stored_held(previous.as_ref())?, wait.as_ref()),
        |notice| super::stall::queue(s.c, notice),
    );
    if !held.is_empty() {
        state["stall_pending"] = serde_json::to_value(&held)?;
    }
    store.set_loop_state(&state)?;
    let changed = previous.as_ref().is_none_or(|previous| {
        previous["report"]["state"] != state["report"]["state"]
            || previous["report"]["reason"] != state["report"]["reason"]
            || previous["stall"] != state["stall"]
            || previous["stall_pending"] != state["stall_pending"]
    });
    if changed {
        journal(&super::research_root(s.c)?.join("loop.ndjson"), &state)?;
    }
    for reason in failures {
        crate::runtime::diagnostics::note(
            &s.c.directory,
            now,
            "failure",
            json!({"stage":"research_loop_stall_alert","reason":crate::runtime::diagnostics::code(&reason)}),
        );
    }
    if let Err(error) = night_books(s.c, &store, s.last_sealed, &report, now) {
        crate::runtime::diagnostics::note(
            &s.c.directory,
            now,
            "failure",
            json!({"stage":"research_funnel","reason":crate::runtime::harness::failure_reason(error.as_ref())}),
        );
    }
    Ok(report)
}

/// Keep the night's funnel after a step: the first blocking wait, the
/// library's runnable versions after work, and the no-progress notice for
/// the night before, once it has ended.
fn night_books(
    c: &Config,
    store: &Store,
    night: NaiveDate,
    report: &StepReport,
    now: i64,
) -> Result<()> {
    if report.state == "waiting"
        && let Some(reason) = report.reason.as_deref()
    {
        funnel::block(store, night, reason, now)?;
    }
    if report.progressed() {
        store.funnel_runnable(night, funnel::runnable(c)?, now)?;
    }
    for ended in store.funnel_before(night, 1)? {
        if let Some(details) = funnel::idle_notice(&ended) {
            crate::alert::notify(
                c.alert_webhook_file.as_deref(),
                crate::alert::Event::ResearchNightIdle,
                None,
                details,
            )
            .map_err(|_| "research_night_alert_unavailable")?;
            store.funnel_alerted(ended.night, now)?;
        }
    }
    Ok(())
}

/// The durable overnight wait the loop last published, if any.
fn stored_wait(state: Option<&Value>) -> Result<Option<super::stall::NightWait>> {
    state
        .and_then(|state| state.get("stall").cloned())
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| "research_loop_state_invalid".into())
}

/// The notices an earlier step could not hand to the alert store.
fn stored_held(state: Option<&Value>) -> Result<Vec<Value>> {
    let Some(held) = state.and_then(|state| state.get("stall_pending")) else {
        return Ok(Vec::new());
    };
    serde_json::from_value(held.clone()).map_err(|_| "research_loop_state_invalid".into())
}

/// Append a loop state change, so why the loop waited or failed overnight
/// stays readable after later steps overwrite the current state.
fn journal(path: &std::path::Path, line: &Value) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    writeln!(file, "{line}")?;
    Ok(())
}

fn leased(
    s: &mut Step<'_>,
    settings: &AutoresearchSettings,
    store: &mut Store,
    now: i64,
) -> Result<StepReport> {
    let wait = |reason: &str| StepReport {
        state: "waiting",
        reason: Some(reason.to_owned()),
        reason_detail: None,
        tape_state: None,
        tape_session: None,
        experiment_id: None,
        next_step_ms: now.saturating_add(settings.idle_poll_ms),
    };
    // No step before the session's own close plus the configured delay, so the
    // overnight data and the day's books settle first. The wait is derived from
    // the calendar on every step, so a restarted controller keeps it.
    if let Some(opens_at) = super::close_delay_wait(s.c, s.cfg, s.trading_today, now)? {
        return Ok(StepReport {
            next_step_ms: opens_at,
            ..wait("waiting_for_close_delay")
        });
    }
    if let Err(reason) = window(
        s.trading_today,
        s.sealed_today,
        ist_minute(now),
        settings.stop_minute,
    ) {
        return Ok(wait(reason));
    }
    if (s.stop)() {
        return Ok(wait("decision_preempted"));
    }
    let ttl = (settings.turn.timeout_ms as i64).saturating_mul(2) + 900_000;
    let Some(lease) =
        store.acquire_lease(LEASE, s.owner, std::process::id(), now, ttl, &pid_alive)?
    else {
        return Ok(wait("lease_held"));
    };
    let result = advance(s, settings, store, lease.generation, now);
    store.release_lease(LEASE, s.owner)?;
    let mut report = result?;
    if report.state == "waiting" && report.reason.is_none() {
        report.reason = Some("no_eligible_work".into());
    }
    Ok(report)
}

/// Resolve the newest trading session (within `MAX_TAPE_LOOKBACK_SESSIONS` of
/// `last_sealed`) whose daily bars are archived.
pub(super) fn resolve_tape(
    c: &Config,
    last_sealed: NaiveDate,
    tape: &mut dyn FnMut(NaiveDate) -> Result<bool>,
) -> Result<Option<NaiveDate>> {
    if tape(last_sealed)? {
        return Ok(Some(last_sealed));
    }
    let mut day = last_sealed;
    let mut sessions_checked = 0usize;
    for _ in 0..60 {
        let Some(prev) = day.pred_opt() else {
            break;
        };
        day = prev;
        match c.is_trading_day(day) {
            Ok(true) => {
                sessions_checked += 1;
                if tape(day)? {
                    return Ok(Some(day));
                }
                if sessions_checked >= MAX_TAPE_LOOKBACK_SESSIONS {
                    break;
                }
            }
            Ok(false) => {}
            Err(_) => break,
        }
    }
    Ok(None)
}

fn advance(
    s: &mut Step<'_>,
    settings: &AutoresearchSettings,
    store: &mut Store,
    generation: i64,
    now: i64,
) -> Result<StepReport> {
    let wait_with = |reason: &str, previous_tape: Option<NaiveDate>| StepReport {
        state: "waiting",
        reason: Some(reason.to_owned()),
        reason_detail: None,
        tape_state: previous_tape.map(|_| "using_previous_tape"),
        tape_session: previous_tape,
        experiment_id: None,
        next_step_ms: now.saturating_add(settings.idle_poll_ms),
    };
    let done_with =
        |state: &'static str, experiment_id: Option<i64>, previous_tape: Option<NaiveDate>| {
            StepReport {
                state,
                reason: None,
                reason_detail: None,
                tape_state: previous_tape.map(|_| "using_previous_tape"),
                tape_session: previous_tape,
                experiment_id,
                next_step_ms: now,
            }
        };
    let night = s.last_sealed;
    let grant = move |kind| AutoGrant {
        generation,
        kind,
        night,
    };
    let workspace_settings = s
        .cfg
        .workspace
        .as_ref()
        .filter(|w| w.enabled)
        .ok_or("harness_workspace_disabled")?;
    let root = workspace::ensure(&WorkspaceRoot::research(s.c, s.cfg)?, workspace_settings)?;
    skills::import_books(s.c, &workspace_settings.root, &root, store, now)?;
    skills::stage_proposals(&root, store, now)?;
    skills::materialize(&root, store)?;
    // Only the lease holder runs turns, so an open reservation is a dead turn's.
    store.settle_abandoned_turns(None)?;
    let (campaign, resolved_tape) = match store.campaign(&settings.campaign.name)? {
        Some(campaign) => (campaign, None),
        None => match resolve_tape(s.c, s.last_sealed, s.tape)? {
            Some(tape_day) => (
                jobs::ensure_campaign(store, s.c, s.cfg, settings, tape_day, now)?,
                Some(tape_day),
            ),
            None => return Ok(wait_with("waiting_for_tape", None)),
        },
    };
    let previous_tape = resolved_tape
        .filter(|tape_day| *tape_day < s.last_sealed)
        .or_else(|| {
            jobs::complete_month_end(s.last_sealed)
                .filter(|expected_to| campaign.development_to < *expected_to)
                .map(|_| campaign.development_to)
        });
    let wait = |reason: &str| wait_with(reason, previous_tape);
    let done = |state: &'static str, experiment_id: Option<i64>| {
        done_with(state, experiment_id, previous_tape)
    };
    if campaign.status != "active" {
        return Ok(wait("campaign_closed"));
    }
    if campaign.trial_cap != settings.campaign.trial_cap {
        store.set_trial_cap(campaign.id, settings.campaign.trial_cap)?;
    }
    let day_start = ist_midnight_ms(ist_date(now));
    if let Some((experiment, attempt)) = store.unfinished(campaign.id)? {
        if store.consecutive_failures(day_start)? >= settings.max_consecutive_failures {
            return Ok(wait("infrastructure_failures"));
        }
        let state = drive(s, settings, store, generation, &experiment, &attempt, now)?;
        jobs::mirror_experiment(s.c, s.cfg, store, experiment.id)?;
        return Ok(if state == "research_compute_busy" {
            wait(state)
        } else {
            done(state, Some(experiment.id))
        });
    }
    let drafts = store.skills(Some("proposed"))?;
    let reviewer = s
        .cfg
        .agent
        .as_ref()
        .is_some_and(|agent| agent.lanes.contains_key(&Lane::Review));
    if settings.skill_review && reviewer && !drafts.is_empty() {
        let mut items = Vec::new();
        for draft in drafts.iter().take(4) {
            let text = String::from_utf8_lossy(&store.object(&draft.digest)?).into_owned();
            let findings = draft
                .finding_ids
                .iter()
                .filter_map(|id| store.finding(*id).ok().flatten())
                .collect::<Vec<_>>();
            items.push(
                json!({"name":draft.name,"digest":draft.digest,"text":text,"findings":findings}),
            );
        }
        let brief = json!({"kind":"skill_review","drafts":items,"instructions":REVIEW_TASK});
        let plan = plan(settings, grant(TurnKind::SkillReview), brief, None, now);
        return Ok(match gated_turn(s, settings, store, plan, now)? {
            Err(reason) => wait(reason),
            Ok(end) => {
                for draft in drafts.iter().take(4) {
                    let verdict = end
                        .skill_verdicts
                        .iter()
                        .find(|v| v.name == draft.name && v.digest == draft.digest);
                    let (approve, reason) = match verdict {
                        Some(v) => (v.approve, v.reason.as_str()),
                        None => (false, "review_no_verdict"),
                    };
                    store.review_skill(
                        &draft.name,
                        &draft.digest,
                        approve,
                        reason,
                        "review",
                        now,
                    )?;
                }
                skills::materialize(&root, store)?;
                done("skills_reviewed", None)
            }
        });
    }
    let progress = Progress {
        trials: store.trials(campaign.id)?,
        cap: campaign.trial_cap.min(settings.campaign.trial_cap),
        goal_met: match settings.goal.target_incumbents {
            0 => false,
            target => store.cells(campaign.id)?.len() >= target as usize,
        },
    };
    if progress.qualifies() {
        let state = super::qualification::advance(
            s.c,
            s.cfg,
            store,
            &campaign,
            s.last_sealed,
            now,
            s.stop,
        )?;
        let translated = state == "holdout_passed" && finalist_translated(store, campaign.id)?;
        if let Some(reason) = progress.after_qualification(state, translated) {
            return Ok(wait(reason));
        }
    }
    if store.consecutive_failures(day_start)? >= settings.max_consecutive_failures {
        return Ok(wait("infrastructure_failures"));
    }
    if let Some(reason) = settings
        .day_limits()
        .variant_refusal(&store.day_spend(ist_date(now))?)
    {
        return Ok(wait(reason));
    }
    let mut brief = goal_brief(s.c, store, settings, &campaign, now)?;
    if let Some(plan_settings) = settings.plan.as_ref()
        && store.funnel(night)?.is_none_or(|n| n.plan_state.is_none())
    {
        brief["kind"] = json!("autoresearch_plan");
        brief["night"] = json!(night);
        brief["executor_task"] = brief["instructions"].take();
        brief["instructions"] = json!(PLAN_TASK);
        brief["funnel"] = funnel::view(store, night)?;
        brief["library_runnable"] = serde_json::to_value(funnel::runnable(s.c)?)?;
        let mut turn = plan(
            settings,
            grant(TurnKind::Plan),
            brief,
            Some(campaign.id),
            now,
        );
        turn.calls = plan_settings.max_calls;
        turn.model = Some(plan_settings.model.clone());
        let state = match gated_turn(s, settings, store, turn, now)? {
            Err(reason) => reason,
            Ok(end) if end.result == TurnResult::Unanswered => "plan_model_unavailable",
            Ok(end) if end.result == TurnResult::Failed => "plan_turn_failed",
            Ok(end) if end.text.trim().is_empty() => "plan_empty",
            Ok(end) => {
                write_plan(&plan_path(&root, night), &end.text)?;
                "written"
            }
        };
        // Once per night whatever happened: a planner outage never holds the
        // research lane, which runs its goal turns without a plan.
        store.funnel_plan(night, state, now)?;
        return Ok(done("night_planned", None));
    }
    if let Some(text) = read_plan(&plan_path(&root, night))? {
        brief["night_plan"] = json!({
            "path": format!("plans/{night}.md"),
            "text": text,
            "use": "Work through these experiments in order. Each names its sleeve, parameters and stop rule; when one stops, record a finding and move to the next.",
        });
    }
    let turn = plan(
        settings,
        grant(TurnKind::Goal),
        brief,
        Some(campaign.id),
        now,
    );
    let end = gated_turn(s, settings, store, turn, now)?;
    if end.is_ok() {
        store.funnel_count(night, FunnelCount::GoalTurn, now)?;
    }
    Ok(match end {
        Err(reason) => wait(reason),
        // The next step qualifies a goal that this turn met.
        Ok(end) if end.result == TurnResult::Ok => done("goal_step_finished", None),
        Ok(_) => done("goal_turn_failed", None),
    })
}

/// Where the plan step writes the night's plan in the research workspace.
fn plan_path(root: &std::path::Path, night: NaiveDate) -> std::path::PathBuf {
    root.join("plans").join(format!("{night}.md"))
}

fn write_plan(path: &std::path::Path, text: &str) -> Result<()> {
    let dir = path.parent().ok_or("research_plan_path_invalid")?;
    std::fs::create_dir_all(dir)?;
    let clipped: String = text.chars().take(MAX_PLAN_CHARS).collect();
    std::fs::write(path, clipped)?;
    Ok(())
}

/// The night's plan, bounded, when the plan step wrote one.
fn read_plan(path: &std::path::Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text.chars().take(MAX_PLAN_CHARS).collect())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("research_plan_unreadable".into()),
    }
}

/// How far a campaign has come, as the loop decides whether to confirm.
#[derive(Clone, Copy, Debug)]
pub(super) struct Progress {
    pub trials: u32,
    pub cap: u32,
    /// The goal's incumbent target is set and reached.
    pub goal_met: bool,
}

impl Progress {
    /// Confirm once the goal is met or one trial is left for the translation.
    pub(super) fn qualifies(self) -> bool {
        self.goal_met || self.trials >= self.cap.saturating_sub(1).max(1)
    }

    /// The wait after qualification advanced to `state`, or `None` to run a
    /// turn. A passed finalist keeps the loop running until a translation is
    /// kept or the translation allowance past the cap is spent; a met goal
    /// waits only once its confirmation has ended.
    pub(super) fn after_qualification(
        self,
        state: &'static str,
        translated: bool,
    ) -> Option<&'static str> {
        let goal = |reason| {
            Some(if self.goal_met {
                "goal_achieved"
            } else {
                reason
            })
        };
        match state {
            "holdout_passed" if translated => goal("holdout_passed"),
            "holdout_passed"
                if self.trials
                    >= self
                        .cap
                        .saturating_add(nivra_core::autoresearch::TRANSLATION_TRIALS) =>
            {
                goal("trial_allowance_spent")
            }
            "holdout_passed" => None,
            "holdout_finished" => goal("holdout_finished"),
            "qualification_no_finalist" if self.trials >= self.cap => Some("trial_allowance_spent"),
            other => Some(other),
        }
    }
}

/// Whether the confirmed finalist has a kept quote replay translation.
fn finalist_translated(store: &Store, campaign: i64) -> Result<bool> {
    let Some(finalist) = store
        .holdout(campaign)?
        .map(|holdout| store.experiment(holdout.finalist))
        .transpose()?
        .flatten()
    else {
        return Ok(false);
    };
    Ok(store
        .accepted_quote_child(&finalist.source_blob, &finalist.params_blob)?
        .is_some())
}

fn plan(
    settings: &AutoresearchSettings,
    grant: AutoGrant,
    brief: Value,
    campaign_id: Option<i64>,
    cutoff_ms: i64,
) -> TurnPlan {
    TurnPlan {
        lane: match grant.kind {
            TurnKind::SkillReview => Lane::Review,
            TurnKind::Goal | TurnKind::Plan => Lane::Research,
        },
        kind: grant.kind,
        brief,
        grant,
        campaign_id,
        cutoff_ms,
        day_budget: None,
        calls: settings.turn.calls,
        cost_usd: settings.turn.usd,
        max_tool_calls: settings.turn.max_tool_calls,
        timeout_ms: settings.turn.timeout_ms,
        model: None,
    }
}

/// Clamp a turn's upfront reservation to the day's remaining allowance so a
/// configured per-turn cap equal to the daily cap never blocks later turns
/// (such as `SkillReview`) while budget remains. Still reserves at least 1
/// call / 1 microdollar so an exhausted day is refused by `turn_refusal`.
pub(crate) fn clamp_turn_reservation(
    plan_calls: u64,
    plan_cost_usd: f64,
    spent: &nivra_core::autoresearch::DaySpend,
    limits: &nivra_core::autoresearch::DayLimits,
) -> (u64, i64) {
    let rem_calls = limits.calls.saturating_sub(spent.calls);
    let rem_usd = limits.usd_micros.saturating_sub(spent.usd_micros);
    (
        plan_calls.min(rem_calls).max(1),
        usd_micros(plan_cost_usd).min(rem_usd).max(1),
    )
}

/// Reserve the turn's worst case against today's ceilings, run it, then
/// settle the reservation to what the provider reported, once. `Ok(Err)` means
/// the model did no work, so the caller keeps its item for a later turn.
fn gated_turn(
    s: &mut Step<'_>,
    settings: &AutoresearchSettings,
    store: &mut Store,
    mut plan: TurnPlan,
    now: i64,
) -> Result<std::result::Result<TurnEnd, &'static str>> {
    if store
        .model_outage()?
        .retry_at_ms()
        .is_some_and(|retry_at| now < retry_at)
    {
        return Ok(Err(MODEL_UNAVAILABLE));
    }
    let key = format!(
        "turn:{}:{now}:{}",
        s.owner,
        json!(plan.kind).as_str().unwrap_or("turn")
    );
    let day = ist_date(now);
    let limits = settings.day_limits();
    let spent = store.day_spend(day)?;
    let (reserve_calls, reserved) =
        clamp_turn_reservation(plan.calls, plan.cost_usd, &spent, &limits);
    if let Err(reason) = store.reserve_turn(&key, day, reserve_calls, reserved, &limits, now)? {
        return Ok(Err(reason));
    }
    plan.calls = reserve_calls;
    plan.cost_usd = reserved as f64 / 1_000_000.0;
    plan.day_budget = Some(ResearchDayBudget {
        calls: limits.calls.saturating_sub(spent.calls),
        usd_micros: limits.usd_micros.saturating_sub(spent.usd_micros),
    });
    match s.turns.run(&plan) {
        // The planner's own model being out says nothing about the research
        // model, so it starts no outage backoff for the goal turns.
        Ok(end) if end.result == TurnResult::Unanswered && plan.kind != TurnKind::Plan => {
            store.settle_unanswered_turn(&key, end.calls, usd_micros(end.cost_usd))?;
            Ok(Err(MODEL_UNAVAILABLE))
        }
        Ok(end) => {
            store.settle_turn(&key, end.calls, usd_micros(end.cost_usd))?;
            Ok(Ok(end))
        }
        Err(error) => {
            // The provider may have billed before the failure: keep the worst case.
            store.settle_turn(&key, plan.calls, reserved)?;
            Err(error)
        }
    }
}

/// Move the unfinished experiment one transition forward. Only the lease
/// holder runs jobs, so an attempt still marked running belonged to a process
/// that died: it fails, and the next step retries the frozen experiment as a
/// new attempt without spending another trial.
fn drive(
    s: &mut Step<'_>,
    settings: &AutoresearchSettings,
    store: &mut Store,
    generation: i64,
    experiment: &Experiment,
    attempt: &Attempt,
    now: i64,
) -> Result<&'static str> {
    match attempt.state.as_str() {
        "reserved" => Ok(
            match jobs::evaluate(
                s.c, s.cfg, store, experiment, attempt.id, generation, now, s.stop,
            )? {
                Some((outcome, _)) => {
                    let night = s.last_sealed;
                    store.funnel_count(
                        night,
                        match experiment.stage {
                            Stage::QuoteReplay => FunnelCount::QuoteReplayBacktest,
                            _ => FunnelCount::BarBacktest,
                        },
                        now,
                    )?;
                    if store
                        .experiment(experiment.id)?
                        .is_some_and(|e| e.verdict.is_some())
                    {
                        store.funnel_count(night, FunnelCount::Verdict, now)?;
                    }
                    outcome_state(&outcome)
                }
                None => "research_compute_busy",
            },
        ),
        "running" => {
            let interrupted = Outcome::Failed {
                reason: "research_attempt_interrupted".into(),
            };
            store.finish(attempt.id, generation, &interrupted, now)?;
            Ok(outcome_state(&interrupted))
        }
        "failed" if attempt.attempt_no >= settings.max_attempts => {
            store.abandon(experiment.id, "research_attempts_exhausted", now)?;
            Ok("abandoned")
        }
        _ => {
            let deadline = now.saturating_add(settings.turn.timeout_ms as i64);
            store.next_attempt(experiment.id, generation, deadline, now)?;
            Ok("retrying")
        }
    }
}

fn outcome_state(outcome: &Outcome) -> &'static str {
    match outcome {
        Outcome::Scored { .. } => "scored",
        Outcome::Invalid { .. } => "invalid",
        Outcome::Failed { .. } => "failed",
        Outcome::Preempted { .. } => "preempted",
    }
}

fn experiment_fact(store: &Store, experiment: &Experiment) -> Result<Value> {
    let idea = store.idea(experiment.idea_id)?;
    Ok(json!({
        "experiment_id":experiment.id,"ordinal":experiment.ordinal,"stage":experiment.stage,
        "status":experiment.status,"verdict":experiment.verdict,"reason":experiment.reason,
        "report_sha256":experiment.report_blob,
        "net_pnl":experiment.score.as_ref().map(|s| s.net_pnl),
        "max_drawdown_bps":experiment.score.as_ref().map(|s| s.max_drawdown_bps),
        "source_path":experiment.source_path,"source_sha256":experiment.source_blob,
        "idea":idea.map(|idea| json!({"idea_id":idea.id,"family":idea.family,"regime":idea.regime,
            "hypothesis":idea.hypothesis,"falsifier":idea.falsifier,"parent_experiment_id":idea.parent_experiment_id})),
    }))
}

/// The goal turn's brief: the campaign, its incumbents and recent verdicts,
/// the next slot, unassigned day ideas and the allowance left.
fn goal_brief(
    c: &Config,
    store: &Store,
    settings: &AutoresearchSettings,
    campaign: &Campaign,
    now: i64,
) -> Result<Value> {
    let manifest: jobs::BarManifest =
        serde_json::from_slice(&store.object(&campaign.manifest_digest)?)
            .map_err(|_| "autoresearch_campaign_upgrade_required")?;
    let holdout = store.holdout(campaign.id)?;
    let confirmed = holdout
        .as_ref()
        .filter(|h| h.verdict.as_deref() == Some("keep"));
    let trials = store.trials(campaign.id)?;
    let recent = store.recent_experiments(campaign.id, 8)?;
    let cells = store.cells(campaign.id)?;
    let unassigned_ideas = store.unassigned_ideas(20)?;
    let unassigned_findings = store.unattached_findings(20)?;
    let failure = recent
        .iter()
        .any(|e| e.verdict.as_deref() == Some("reject") || e.status == "invalid");
    let next = slot(u64::from(trials), !cells.is_empty(), failure);
    let mut incumbents = Vec::new();
    for cell in &cells {
        if let Some(experiment) = store.experiment(cell.incumbent_experiment_id)? {
            incumbents.push(experiment_fact(store, &experiment)?);
        }
    }
    let mut stalled = Vec::new();
    for family in ["trend", "reversal", "breakout"] {
        if store.family_stall(campaign.id, family)? >= settings.family_stall {
            stalled.push(family);
        }
    }
    let spent = store.day_spend(ist_date(now))?;
    let limits = settings.day_limits();
    let mut brief = json!({
        "kind":"autoresearch_goal",
        "campaign":{"name":campaign.name,"segment":campaign.segment,
            "development_from":campaign.development_from,"development_to":campaign.development_to,
            "selection_from":campaign.selection_from,"capital_rupees":manifest.capital,
            "trials_used":trials,"trial_cap":campaign.trial_cap},
        "confirmed_finalist":confirmed.map(|h| json!({"experiment_id":h.finalist,"evidence":h.evidence})),
        "slot":next,
        "slot_meaning":match next {
            Slot::MutateIncumbent => "Change one thing in an incumbent below and name it as the parent.",
            Slot::RevisitFailure => "Revisit a recorded failure with a distinct causal fix.",
            Slot::NewFamily => "Try a new mechanism from a family without an incumbent.",
        },
        "incumbents":incumbents,
        "recent":recent.iter().map(|e| experiment_fact(store, e)).collect::<Result<Vec<_>>>()?,
        "unassigned_ideas":unassigned_ideas.iter().map(|idea| json!({
            "idea_id":idea.id,"family":idea.family,"regime":idea.regime,
            "mechanism_key":idea.mechanism_key,"hypothesis":idea.hypothesis,
            "falsifier":idea.falsifier,"comparator":idea.comparator,
            "parent_experiment_id":idea.parent_experiment_id,"created_at_ms":idea.created_at_ms
        })).collect::<Vec<_>>(),
        "unassigned_findings":unassigned_findings,
        "closed_families":stalled,
        "allowance":{"day_variants_left":limits.variants.saturating_sub(spent.variants),
            "day_turns_left":limits.turns.saturating_sub(spent.turns),
            "trials_left":campaign.trial_cap.saturating_add(if confirmed.is_some() {
                nivra_core::autoresearch::TRANSLATION_TRIALS
            } else {
                0
            }).saturating_sub(trials)},
        "instructions":if confirmed.is_some() {
            "Daily bar confirmation is complete (`stage: bars` is frozen for this campaign). Submit a `strategy_actions_luau_v1` translation of the confirmed finalist with `stage: quote_replay` (record a new `idea_id` whenever you change source or params — `quote_draft_frozen` only locks edits to the same `idea_id`). While waiting for a fresh held-out quote session, continue climbing `option_backtest` (passing strategies auto-register into the options library) and `minute_backtest`."
        } else { GOAL_TASK },
        "goal":{
            "objective":settings.goal.objective,
            "target_incumbents":settings.goal.target_incumbents,
            "current_incumbents":cells.len(),
            "continuous_until_budget_or_window":settings.goal.target_incumbents == 0,
        },
    });
    if c.nifty_options.enabled {
        let schedule = c.sleeves.options.slot_schedule;
        let library = crate::runtime::strategy_library::root(c)
            .ok()
            .map(crate::runtime::strategy_library::Library::at);
        let mut slot_coverage = serde_json::Map::new();
        for s in nivra_core::book::SessionSlot::ALL {
            let w = schedule.window(s);
            let accepted = library
                .as_ref()
                .and_then(|lib| lib.selectable_options(Some(s)).ok())
                .map_or(0, |entries| entries.len());
            slot_coverage.insert(
                s.as_str().to_owned(),
                json!({
                    "entry_from": w.entry_from,
                    "entry_until": w.entry_until,
                    "flatten_at": w.flatten_at,
                    "accepted_strategies": accepted,
                }),
            );
        }
        brief["options_backtest"] = json!({
            "enabled": true,
            "tool": "option_backtest",
            "abi": "strategy_actions_luau_v1",
            "capital_rupees": c.sleeves.options.capital,
            "slots": slot_coverage,
            "acceptance": "Pass `slot` (`open`, `midday`, or `afternoon`). Gate: sessions.run >= 200; on both normal_spread and double_spread: net_pnl > 0, trades >= 20, no strategy_failures, max_drawdown_bps <= 3000. A pass registers the strategy for that slot.",
            "releases": [
                {"name": "nifty_options_minute", "range": "2021-05-24..2026-07-02", "sessions": 1938},
                {"name": "nifty_options_minute_2017", "range": "2017-01-16..2020-12-31", "sessions": 349}
            ],
            "reference_examples": [
                "reference/strategies/nifty_option_orb_vwap.luau",
                "reference/strategies/nifty_option_momentum_pullback.luau"
            ]
        });
    }
    brief["sleeves"] = json!({
        "options_capital_rupees": c.sleeves.options.capital,
        "cash_intraday_capital_rupees": c.sleeves.cash_intraday.capital,
        "cash_swing_capital_rupees": c.sleeves.cash_swing.capital,
        "daily_bar_rules": "sells_first; 80% same-day CNC sale credit settling next session",
    });
    Ok(brief)
}

/// Where a campaign's bar incumbents wait on their way to paper: no finalist
/// confirmed yet or its confirmation rejected (`qualification`), a finalist in
/// its holdout (`holdout`), or a confirmed finalist with no quote-replay
/// translation kept yet (`quote_replay`). `None` without bar incumbents or
/// once a quote-replay incumbent is kept.
fn promotion_blocker(
    store: &nivra_store::research_memory::Store,
    campaign_id: i64,
    holdout: Option<&nivra_store::research_memory::Holdout>,
) -> Result<Option<&'static str>> {
    let mut bars = false;
    for cell in store.cells(campaign_id)? {
        match store
            .experiment(cell.incumbent_experiment_id)?
            .map(|e| e.stage)
        {
            Some(Stage::QuoteReplay) => return Ok(None),
            Some(Stage::Bars) => bars = true,
            _ => {}
        }
    }
    Ok(bars.then(|| match holdout {
        Some(h) if h.state != "retired" => "holdout",
        Some(h) if h.verdict.as_deref() == Some("keep") => "quote_replay",
        _ => "qualification",
    }))
}

/// [`status`] read again only after `research.sqlite` changes, or the date,
/// the calendar facts or the settings it projects do.
#[derive(Default)]
pub(crate) struct StatusReader(Cached<StatusKey, Value>);

type StatusKey = (
    [Option<FileStamp>; 2],
    NaiveDate,
    (bool, bool, NaiveDate),
    Option<i64>,
    AutoresearchSettings,
);

impl StatusReader {
    pub(crate) fn read(&mut self, c: &Config, cfg: &PlannerConfig, now: i64) -> Value {
        let Some(settings) = enabled(cfg) else {
            return json!({"enabled":false});
        };
        let key = (|| {
            let db = FileStamp::sqlite(&super::research_root(c).ok()?.join("research.sqlite"))?;
            let calendar = super::cli::calendar(c, now);
            let opens_at = super::close_delay_wait(c, cfg, calendar.0, now).ok()?;
            Some((db, ist_date(now), calendar, opens_at, settings.clone()))
        })();
        self.0.get(key, || status(c, cfg, now))
    }
}

/// The loop's state for the dashboard: the last step, today's budget left,
/// the campaign allowance and the latest verdict. Read only.
pub(crate) fn status(c: &Config, cfg: &PlannerConfig, now: i64) -> Value {
    let Some(settings) = enabled(cfg) else {
        return json!({"enabled":false});
    };
    let read = || -> Result<Value> {
        let store = open(c)?;
        let state = store.loop_state()?;
        let campaign = store.campaign(&settings.campaign.name)?;
        let spent = store.day_spend(ist_date(now))?;
        let limits = settings.day_limits();
        let (trials, latest, kept) = match &campaign {
            Some(campaign) => (
                Some(store.trials(campaign.id)?),
                store
                    .recent_experiments(campaign.id, 1)?
                    .first()
                    .map(|e| experiment_fact(&store, e))
                    .transpose()?,
                store.cells(campaign.id)?.len(),
            ),
            None => (None, None, 0),
        };
        let report = state
            .as_ref()
            .map(|s| s["report"].clone())
            .unwrap_or(Value::Null);
        let stall = state
            .as_ref()
            .map(|s| s["stall"].clone())
            .unwrap_or(Value::Null);
        let (trading_today, _, last_sealed) = super::cli::calendar(c, now);
        // The night the loop is waiting for, derived from the calendar rather
        // than the last report, so the next work time survives a restart.
        let opens_at = super::close_delay_wait(c, cfg, trading_today, now)?;
        let next_work = match opens_at {
            Some(opens_at) => Value::from(opens_at),
            None => report["next_step_ms"].clone(),
        };
        let previous_tape = campaign
            .as_ref()
            .filter(|campaign| {
                jobs::complete_month_end(last_sealed)
                    .is_some_and(|expected_to| campaign.development_to < expected_to)
            })
            .map(|campaign| campaign.development_to);
        let tape_state = previous_tape
            .map(|_| Value::String("using_previous_tape".into()))
            .unwrap_or_else(|| report["tape_state"].clone());
        let tape_session = previous_tape
            .map(|day| Value::String(day.to_string()))
            .unwrap_or_else(|| report["tape_session"].clone());
        let holdout = campaign
            .as_ref()
            .map(|campaign| store.holdout(campaign.id))
            .transpose()?
            .flatten();
        let promotion_blocker = campaign
            .as_ref()
            .map(|campaign| promotion_blocker(&store, campaign.id, holdout.as_ref()))
            .transpose()?
            .flatten();
        Ok(json!({
            "enabled":true,
            "state":report["state"],"reason":report["reason"],
            "reason_detail":report["reason_detail"],
            "stall":stall,
            "tape_state":tape_state,"tape_session":tape_session,
            "next_step_ms":report["next_step_ms"],
            "next_work_ms":next_work,
            "close_delay_minutes":settings.delay_after_close_minutes,
            "last_step_ms":state.as_ref().map(|s| s["at_ms"].clone()),
            "budget":{
                "variants_left":limits.variants.saturating_sub(spent.variants),
                "turns_left":limits.turns.saturating_sub(spent.turns),
                "calls_left":limits.calls.saturating_sub(spent.calls),
                "usd_left":(limits.usd_micros - spent.usd_micros).max(0) as f64 / 1_000_000.0,
                "variants":limits.variants,"turns":limits.turns,"calls":limits.calls,
                "usd":settings.day.usd,
            },
            "campaign":campaign.as_ref().map(|campaign| json!({"name":campaign.name,
                "trials_used":trials,"trial_cap":campaign.trial_cap,
                "development_from":campaign.development_from,"development_to":campaign.development_to})),
            "holdout":holdout.map(|h| json!({"finalist":h.finalist,"state":h.state,
                "from":h.from,"to":h.to,"verdict":h.verdict,"evidence":h.evidence})),
            "latest":latest,
            "incumbents":kept,
            "promotion_blocker":promotion_blocker,
            "plan_model":settings.plan.as_ref().map(|plan| &plan.model),
            "funnel":funnel::view(&store, last_sealed)?,
        }))
    };
    read().unwrap_or_else(|error| {
        json!({"enabled":true,"state":"unavailable",
            "reason":crate::runtime::harness::failure_reason(error.as_ref())})
    })
}
