//! One durable transition per step, in a fixed order: the research window,
//! the lease, recovery and the library outbox, the scoreboard and forward
//! tests, queued validations and partition rolls, skill review, tonight's
//! quotas, the plan turn and then a goal turn. The controller and the
//! off-hours timer call the same step under the same SQLite lease. One
//! arena that waits on its data or has spent its looks never holds another.
use super::arena::{self, Ctx, index};
use super::runner::ArenaRunner;
use super::{
    AutoGrant, AutoresearchSettings, LEASE, TurnKind, enabled, open, plan, promotion, skills,
};
use crate::runtime::agent::Lane;
use crate::runtime::planner::PlannerConfig;
use crate::runtime::workspace::{self, WorkspaceRoot};
use crate::runtime::{Config, Result};
use chrono::NaiveDate;
use nivra_core::research::*;
use nivra_core::time::ist_date;
use nivra_store::research_memory::Store;
use nivra_store::research_v3::{ArenaStore, ResearchDay};
use serde::Serialize;
use serde_json::{Value, json};

mod prompt;
mod status;
mod turns;
pub(crate) use prompt::render as render_prompt;
pub(crate) use status::{StatusReader, status};
pub(crate) use turns::{SkillVerdict, TurnEnd, TurnPlan, TurnResult, Turns};
use turns::{gated_turn, plan as turn_plan};

/// Load an editable autoresearch task prompt from `<prompts_dir>/tasks/<name>.md`
/// on every turn so edits on the host take effect without recompiling Rust.
/// When no `agent` prompts directory is configured (in-process unit tests),
/// return a short placeholder rather than compiling prompt prose into the binary.
fn load_task_prompt(cfg: &PlannerConfig, name: &str) -> Result<String> {
    if let Some(dir) = cfg.agent.as_ref().and_then(|a| a.prompts_dir()) {
        let path = dir.join("tasks").join(format!("{name}.md"));
        let text = std::fs::read_to_string(&path)
            .map_err(|_| format!("autoresearch_prompt_missing:{name}"))?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(format!("autoresearch_prompt_empty:{name}").into());
        }
        return Ok(trimmed.to_owned());
    }
    Ok(format!(
        "Execute task `{name}` according to the brief below."
    ))
}

/// Night idle goal turns (no Explore spent) that end a night whose queue is
/// empty.
const MAX_IDLE_GOAL_TURNS: i64 = 2;

pub(crate) struct Step<'a> {
    pub c: &'a Config,
    pub cfg: &'a PlannerConfig,
    /// The entry point and process holding the lease, e.g. `controller:123`.
    pub owner: &'a str,
    pub clock: &'a dyn Fn() -> i64,
    pub turns: &'a mut dyn Turns,
    /// Set when a trading lane turn or host pressure needs the machine.
    pub stop: &'a dyn Fn() -> bool,
    /// The engines that score evaluations.
    pub runner: &'a dyn ArenaRunner,
    pub sealed_today: bool,
    /// The newest sealed session: partitions end on it and the scoreboard
    /// grades it.
    pub last_sealed: NaiveDate,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct StepReport {
    /// `disabled`, `waiting` or what the step did.
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Structured detail for a reason code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason_detail: Option<Value>,
    /// The research night the step served.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub night: Option<NaiveDate>,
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
            night: None,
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
            reason_detail: None,
            night: None,
            next_step_ms: now.saturating_add(settings.idle_poll_ms),
        },
    };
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
    // The step only queues notices: the controller's sender and the timer's
    // tick deliver from the outbox, so a slow receiver never holds a turn.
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
    Ok(report)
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

/// Append a loop state change, so why the loop waited overnight stays
/// readable after later steps overwrite the current state.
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

/// The research night `now` belongs to, keyed by the IST date of
/// `now - stop_minute`, so Friday, Saturday and Sunday each get their own.
/// An after-session night opens at the session's close plus the delay.
pub(crate) fn night_at(
    c: &Config,
    settings: &AutoresearchSettings,
    now: i64,
) -> Result<Option<ResearchNight>> {
    let stop = settings.stop_minute;
    let Some(id) = nivra_core::time::ist_date_opt(now - i64::from(stop) * 60_000) else {
        return Ok(None);
    };
    let start = match super::close_minute(c, id)? {
        Some(close) => (close + settings.delay_after_close_minutes).min(1439),
        None => stop,
    }
    .max(stop);
    Ok(ResearchNight::at(now, start, stop, |day| {
        c.is_trading_day(day).unwrap_or(false)
    }))
}

fn leased(
    s: &mut Step<'_>,
    settings: &AutoresearchSettings,
    store: &mut Store,
    now: i64,
) -> Result<StepReport> {
    let wait = |reason: &str, night: Option<NaiveDate>| StepReport {
        state: "waiting",
        reason: Some(reason.to_owned()),
        reason_detail: None,
        night,
        next_step_ms: now.saturating_add(settings.idle_poll_ms),
    };
    let Some(night) = night_at(s.c, settings, now)? else {
        return Ok(wait("research_window_unavailable", None));
    };
    if now < night.open_ms {
        return Ok(StepReport {
            next_step_ms: night.open_ms,
            ..wait("waiting_for_close_delay", Some(night.night_id))
        });
    }
    if night.kind == NightKind::AfterSession && night.night_id == ist_date(now) && !s.sealed_today {
        return Ok(wait("waiting_for_seal", Some(night.night_id)));
    }
    if (s.stop)() {
        return Ok(wait("decision_preempted", Some(night.night_id)));
    }
    let ttl = (settings.turn.timeout_ms as i64).saturating_mul(2) + 900_000;
    let Some(lease) =
        store.acquire_lease(LEASE, s.owner, std::process::id(), now, ttl, &pid_alive)?
    else {
        return Ok(wait("lease_held", Some(night.night_id)));
    };
    let result = advance(s, settings, store, lease.generation, night, now);
    store.release_lease(LEASE, s.owner, lease.generation)?;
    let mut report = result?;
    report.night = Some(night.night_id);
    if report.state == "waiting" && report.reason.is_none() {
        report.reason = Some("no_eligible_work".into());
    }
    Ok(report)
}

/// One unit of the nightly scoreboard for the last sealed session, then the
/// forward tests and rungs every step: `Some(state)` when it scored a batch.
fn scoreboard(
    s: &Step<'_>,
    settings: &AutoresearchSettings,
    store: &mut Store,
    arenas: &mut ArenaStore,
    now: i64,
) -> Option<&'static str> {
    use crate::runtime::qualification::{Outcome, step};
    let mut tape = |session| crate::runtime::qualification::archive_option_tape(s.c, session);
    let scored = match step(s.c, s.cfg, store, s.last_sealed, s.stop, &mut tape, now) {
        Ok(Outcome::Scored(state)) => Some(state),
        Ok(Outcome::Wait(_) | Outcome::Settled) => None,
        Err(error) => {
            note(s.c, now, "scoreboard", error.as_ref());
            None
        }
    };
    // Every arena's forward rows advance on whatever was scored, so one
    // sleeve's missing tape never holds another's forward test.
    let forward = promotion::forward(settings, store, arenas, now)
        .and_then(|_| promotion::publish_rungs(s.c, settings, arenas).map(drop));
    if let Err(error) = forward {
        note(s.c, now, "forward_test", error.as_ref());
    }
    scored
}

fn note(c: &Config, now: i64, stage: &str, error: &(dyn std::error::Error + 'static)) {
    crate::runtime::diagnostics::note(
        &c.directory,
        now,
        "failure",
        json!({"stage":stage,"reason":crate::runtime::harness::failure_reason(error)}),
    );
}

/// How much each arena needs tonight's Explore budget.
fn deficits(
    settings: &AutoresearchSettings,
    arenas: &ArenaStore,
    blocked: &[(ArenaId, String)],
    now: i64,
) -> Result<[ArenaDeficit; 5]> {
    let promotions = arenas.promotions()?;
    let mut out = [ArenaDeficit::default(); 5];
    for arena in ArenaId::ALL {
        let s = settings.arena(arena);
        let Some(partition) = arenas.active_partition(arena)? else {
            continue;
        };
        let mine: Vec<_> = promotions.iter().filter(|p| p.arena == arena).collect();
        let scored = arenas.scored(partition.id, Tier::Explore)?;
        let passes = scored
            .iter()
            .filter(|e| e.verdict.as_deref() == Some("pass"))
            .count();
        let forward = mine
            .iter()
            .filter(|p| p.state == PromotionState::Forward)
            .count() as u32;
        out[index(arena)] = ArenaDeficit {
            ready: s.enabled
                && !blocked.iter().any(|(a, _)| *a == arena)
                && partition.looks_used < partition.look_budget,
            no_eligible: !mine.iter().any(|p| {
                matches!(
                    p.state,
                    PromotionState::Eligible | PromotionState::Probation
                )
            }),
            free_forward_slots: s.forward_capacity.saturating_sub(forward),
            recent_demotion: mine.iter().any(|p| {
                matches!(p.state, PromotionState::Demoted | PromotionState::Retired)
                    && now - p.updated_ms < 7 * 86_400_000
            }),
            ucb_pass_rate: (passes as f64 + 1.) / (scored.len() as f64 + 2.),
            exhaustion_penalty: f64::from(partition.looks_used) / f64::from(partition.look_budget),
        };
    }
    Ok(out)
}

/// Tonight's row: created once with the allocator's quotas.
fn open_day(
    settings: &AutoresearchSettings,
    arenas: &ArenaStore,
    night: ResearchNight,
    blocked: &[(ArenaId, String)],
    now: i64,
) -> Result<ResearchDay> {
    if let Some(day) = arenas.day(night.night_id)? {
        return Ok(day);
    }
    let quotas = allocate(
        &deficits(settings, arenas, blocked, now)?,
        settings.day.variants,
        u64::from(settings.day.compute_minutes) * 60_000,
    );
    let blocked: serde_json::Map<String, Value> = blocked
        .iter()
        .map(|(a, r)| (a.as_str().to_owned(), json!(r)))
        .collect();
    let day = ResearchDay {
        night,
        quotas,
        plan_state: None,
        plan_blob: None,
        replans: 0,
        stop_reason: None,
        counters: json!({"explore":{},"blocked":blocked}),
        updated_ms: now,
    };
    arenas.upsert_day(&day)?;
    Ok(day)
}

fn advance(
    s: &mut Step<'_>,
    settings: &AutoresearchSettings,
    store: &mut Store,
    generation: i64,
    night: ResearchNight,
    now: i64,
) -> Result<StepReport> {
    let id = night.night_id;
    let wait = |reason: &str| StepReport {
        state: "waiting",
        reason: Some(reason.to_owned()),
        reason_detail: None,
        night: Some(id),
        next_step_ms: now.saturating_add(settings.idle_poll_ms),
    };
    let done = |state: &'static str| StepReport {
        state,
        reason: None,
        reason_detail: None,
        night: Some(id),
        next_step_ms: now,
    };
    let grant = move |kind| AutoGrant {
        generation,
        kind,
        night: id,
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
    let mut arenas = super::open_arena(s.c)?;
    arena::recover(&mut arenas, generation, now)?;
    promotion::flush_library(s.c, s.cfg, store, &mut arenas, now)?;
    if let Some(state) = scoreboard(s, settings, store, &mut arenas, now) {
        return Ok(done(state));
    }
    let x = Ctx {
        c: s.c,
        cfg: s.cfg,
        settings,
        runner: s.runner,
        now,
        stop: s.stop,
    };
    if arena::drain_validations(&x, store, &mut arenas, generation, id)? > 0 {
        return Ok(done("validations_run"));
    }
    let blocked = arena::ensure_partitions(&x, &mut arenas, id, s.last_sealed)?;
    if let Some(state) = review(s, settings, store, &root, grant(TurnKind::SkillReview), now)? {
        return Ok(match state {
            Ok(state) => done(state),
            Err(reason) => wait(reason),
        });
    }
    let mut day = open_day(settings, &arenas, night, &blocked, now)?;
    let failed = day.counters["failed_turns"].as_i64().unwrap_or(0);
    if failed >= i64::from(settings.max_consecutive_failures) {
        return Ok(wait("infrastructure_failures"));
    }
    let spent = store.day_spend(ist_date(now))?;
    let turns_left = settings.day.turns.saturating_sub(spent.turns);
    if let Some(plan_settings) = settings.plan.as_ref() {
        let first = day.plan_state.is_none();
        if first || plan::replan_due(settings, &arenas, &day, turns_left, now)? {
            let mut cards = Vec::new();
            for arena in ArenaId::ALL {
                let reason = blocked
                    .iter()
                    .find(|(a, _)| *a == arena)
                    .map(|(_, r)| r.as_str());
                let mut card = plan::card(settings, store, &arenas, id, arena, reason)?;
                card["parents"] = json!(plan::parents(&arenas, arena)?);
                cards.push(card);
            }
            let instructions = load_task_prompt(s.cfg, "autoresearch_plan")?;
            let brief = json!({
                "kind":"autoresearch_plan","night":id,"ideas_dir":format!("ideas/{id}"),
                "instructions":instructions,"replan":!first,
                "arenas":cards,"queue":plan::queue(&arenas, id)?,
            });
            let mut turn = turn_plan(settings, grant(TurnKind::Plan), brief, now);
            turn.model = Some(plan_settings.model.clone());
            let (state, written) = match gated_turn(s, settings, store, turn, now)? {
                Err(reason) => (reason.to_owned(), Value::Null),
                Ok(end) if end.result == TurnResult::Unanswered => {
                    ("plan_model_unavailable".into(), Value::Null)
                }
                Ok(end) if end.result == TurnResult::Failed => {
                    ("plan_turn_failed".into(), Value::Null)
                }
                Ok(end) => match plan::admit(settings, &arenas, &day, &end.text, now) {
                    Ok((ids, refused)) => (
                        "written".into(),
                        json!({"ideas":ids,"refused":refused,"text":end.text}),
                    ),
                    Err(error) => (
                        crate::runtime::harness::failure_reason(error.as_ref()),
                        json!({"text":end.text}),
                    ),
                },
            };
            // A plan or re-plan is spent whatever happened, so a planner
            // outage never holds the research lane.
            let mut fresh = arenas.day(id)?.unwrap_or(day);
            fresh.plan_state = Some(state);
            fresh.plan_blob = Some(written.to_string());
            fresh.replans += u32::from(!first);
            fresh.updated_ms = now.max(fresh.updated_ms);
            arenas.upsert_day(&fresh)?;
            return Ok(done(if first {
                "night_planned"
            } else {
                "night_replanned"
            }));
        }
    }
    if let Some(reason) = settings.day_limits().variant_refusal(&spent) {
        return Ok(wait(reason));
    }
    let queue = plan::queue(&arenas, id)?;
    let idle = day.counters["idle_goal_turns"].as_i64().unwrap_or(0);
    if queue.is_empty() && (settings.plan.is_some() || idle >= MAX_IDLE_GOAL_TURNS) {
        return Ok(wait("ideas_exhausted"));
    }
    let mut quota = serde_json::Map::new();
    for arena in ArenaId::ALL {
        quota.insert(
            arena.as_str().into(),
            json!(arena::quota_left(&arenas, id, arena)?),
        );
    }
    let spent_before = explore_spent(&day);
    let continuing = day.counters["goal_turns"].as_i64().unwrap_or(0) > 0;
    let instructions = load_task_prompt(s.cfg, "autoresearch_goal")?;
    let continuing_instructions = continuing
        .then(|| load_task_prompt(s.cfg, "autoresearch_goal_continuing"))
        .transpose()?;
    let brief = json!({
        "continuing":continuing,
        "kind":"autoresearch_goal","night":id,"instructions":instructions,
        "continuing_instructions":continuing_instructions,
        "quota_left":quota,"ideas":queue.iter().take(12).collect::<Vec<_>>(),
        "blocked":day.counters["blocked"].clone(),
    });
    let turn = turn_plan(settings, grant(TurnKind::Goal), brief, now);
    let end = gated_turn(s, settings, store, turn, now)?;
    day = arenas.day(id)?.unwrap_or(day);
    let ok = matches!(&end, Ok(end) if end.result == TurnResult::Ok);
    day.counters["goal_turns"] = json!(day.counters["goal_turns"].as_i64().unwrap_or(0) + 1);
    day.counters["failed_turns"] = json!(if ok { 0 } else { failed + 1 });
    day.counters["idle_goal_turns"] = json!(if explore_spent(&day) > spent_before {
        0
    } else {
        idle + 1
    });
    day.updated_ms = now.max(day.updated_ms);
    arenas.upsert_day(&day)?;
    Ok(match end {
        Err(reason) => wait(reason),
        Ok(end) if end.result == TurnResult::Ok => done("goal_step_finished"),
        Ok(_) => done("goal_turn_failed"),
    })
}

fn explore_spent(day: &ResearchDay) -> i64 {
    day.counters["explore"]
        .as_object()
        .map_or(0, |m| m.values().filter_map(Value::as_i64).sum())
}

/// Review up to four learned skill drafts on the review lane, when one is
/// configured. `None` when there is nothing to review.
fn review(
    s: &mut Step<'_>,
    settings: &AutoresearchSettings,
    store: &mut Store,
    root: &std::path::Path,
    grant: AutoGrant,
    now: i64,
) -> Result<Option<std::result::Result<&'static str, &'static str>>> {
    let drafts = store.skills(Some("proposed"))?;
    let reviewer = s
        .cfg
        .agent
        .as_ref()
        .is_some_and(|agent| agent.lanes.contains_key(&Lane::Review));
    if !settings.skill_review || !reviewer || drafts.is_empty() {
        return Ok(None);
    }
    let mut items = Vec::new();
    for draft in drafts.iter().take(4) {
        let text = String::from_utf8_lossy(&store.object(&draft.digest)?).into_owned();
        let findings = draft
            .finding_ids
            .iter()
            .filter_map(|id| store.finding(*id).ok().flatten())
            .collect::<Vec<_>>();
        items
            .push(json!({"name":draft.name,"digest":draft.digest,"text":text,"findings":findings}));
    }
    let instructions = load_task_prompt(s.cfg, "skill_review")?;
    let brief = json!({"kind":"skill_review","drafts":items,"instructions":instructions});
    let turn = turn_plan(settings, grant, brief, now);
    Ok(Some(match gated_turn(s, settings, store, turn, now)? {
        Err(reason) => Err(reason),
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
                store.review_skill(&draft.name, &draft.digest, approve, reason, "review", now)?;
            }
            skills::materialize(root, store)?;
            Ok("skills_reviewed")
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::load_task_prompt;
    use crate::runtime::agent::AgentSettings;
    use crate::runtime::planner::PlannerConfig;
    use serde_json::json;

    #[test]
    fn autoresearch_task_prompts_load_fresh_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let tasks = dir.path().join("tasks");
        std::fs::create_dir_all(&tasks).unwrap();
        let plan_file = tasks.join("autoresearch_plan.md");
        std::fs::write(&plan_file, "initial plan instructions\n").unwrap();
        let agent: AgentSettings = serde_json::from_value(json!({
            "node": "/usr/bin/node",
            "entry": "/opt/nivra/agent/dist/src/main.js",
            "agent_dir": "/var/lib/nivra/pi",
            "prompts": dir.path(),
            "lanes": {
                "research": {
                    "model": {"provider": "fake", "id": "m"},
                    "daily_calls": 10,
                    "daily_cost_usd": 1.0,
                    "turn_timeout_ms": 60000
                }
            }
        }))
        .unwrap();
        let cfg = PlannerConfig {
            agent: Some(agent),
            ..Default::default()
        };
        assert_eq!(
            load_task_prompt(&cfg, "autoresearch_plan").unwrap(),
            "initial plan instructions"
        );
        std::fs::write(&plan_file, "edited directly on vm\n").unwrap();
        assert_eq!(
            load_task_prompt(&cfg, "autoresearch_plan").unwrap(),
            "edited directly on vm"
        );
        assert!(load_task_prompt(&cfg, "missing_task").is_err());
    }
}
