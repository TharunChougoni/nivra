//! One durable transition per step: finish the unfinished experiment, review
//! skill drafts, or run the next goal turn. The controller and the off-hours
//! timer call the same step under the same SQLite lease.
use super::funnel;
use super::jobs;
use super::skills;
use super::{AutoGrant, AutoresearchSettings, LEASE, TurnKind, enabled, open};
use crate::runtime::agent::Lane;
use crate::runtime::planner::PlannerConfig;
use crate::runtime::workspace::{self, WorkspaceRoot};
use crate::runtime::{Config, Result};
use chrono::NaiveDate;
use nivra_core::autoresearch::{night_start_ms, window};
use nivra_core::time::{ist_date, ist_midnight_ms, ist_minute};
use nivra_store::research_memory::{FunnelCount, Store};
use serde::Serialize;
use serde_json::{Value, json};

mod brief;
mod prompt;
mod status;
mod turns;
pub(crate) use brief::idea_files;
pub(crate) use prompt::render as render_prompt;
pub(crate) use status::{StatusReader, status};
#[cfg(test)]
pub(crate) use turns::clamp_turn_reservation;
pub(crate) use turns::{SkillVerdict, TurnEnd, TurnPlan, TurnResult, Turns};
use turns::{drive, gated_turn, plan};

const REVIEW_TASK: &str = "Review each learned skill draft below for the research lane. Approve a reproducible procedure supported by findings from at least two distinct experiments that uses only research tools. Reject a performance claim dressed as a procedure, a draft that conflicts with recorded evidence, or one that asks for tools research does not have. Call skill_verdict once per draft with its name and digest.";
/// Maximum trading sessions before `last_sealed` to fall back when the latest
/// sealed session's daily bars are not archived yet.
pub(crate) const MAX_TAPE_LOOKBACK_SESSIONS: usize = 5;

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
    // The nightly scoreboard comes first, so the night's research reads the
    // rungs the last session earned. A scoreboard that must wait does not
    // hold research back.
    let result = match scoreboard(s, store, now) {
        Some(state) => Ok(StepReport {
            state,
            reason: None,
            reason_detail: None,
            tape_state: None,
            tape_session: None,
            experiment_id: None,
            next_step_ms: now,
        }),
        None => advance(s, settings, store, lease.generation, now),
    };
    store.release_lease(LEASE, s.owner)?;
    let mut report = result?;
    if report.state == "waiting" && report.reason.is_none() {
        report.reason = Some("no_eligible_work".into());
    }
    Ok(report)
}

/// One unit of the nightly scoreboard for the last sealed session: the
/// state to report when it scored a batch, else `None` to go on with research.
fn scoreboard(s: &Step<'_>, store: &mut Store, now: i64) -> Option<&'static str> {
    use crate::runtime::qualification::{Outcome, step};
    let mut tape = |session| crate::runtime::qualification::archive_option_tape(s.c, session);
    match step(s.c, s.cfg, store, s.last_sealed, s.stop, &mut tape, now) {
        Ok(Outcome::Scored(state)) => Some(state),
        Ok(Outcome::Wait(_) | Outcome::Settled) => None,
        Err(error) => {
            crate::runtime::diagnostics::note(
                &s.c.directory,
                now,
                "failure",
                json!({"stage":"scoreboard","reason":crate::runtime::harness::failure_reason(error.as_ref())}),
            );
            None
        }
    }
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
    let (mut campaign, resolved_tape) = match store.campaign(&settings.campaign.name)? {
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
        campaign.trial_cap = settings.campaign.trial_cap;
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
        let promotion = if state == "holdout_passed" {
            finalist_promotion(s.c, store, campaign.id)?
        } else {
            None
        };
        if let Some(reason) = progress.after_qualification(state, promotion) {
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
    let mut brief = brief::goal_brief(s.c, store, settings, &campaign, now)?;
    if let Some(plan_settings) = settings.plan.as_ref()
        && store.funnel(night)?.is_none_or(|n| n.plan_state.is_none())
    {
        brief["kind"] = json!("autoresearch_plan");
        brief["night"] = json!(night);
        brief["ideas_dir"] = json!(brief::ideas_dir(night));
        brief["executor_task"] = brief["instructions"].take();
        brief["instructions"] = json!(brief::PLAN_TASK);
        brief["funnel"] = funnel::view(store, night)?;
        brief["library_runnable"] = serde_json::to_value(funnel::runnable(s.c)?)?;
        let mut turn = plan(
            settings,
            grant(TurnKind::Plan),
            brief,
            Some(campaign.id),
            now,
        );
        turn.model = Some(plan_settings.model.clone());
        let state = match gated_turn(s, settings, store, turn, now)? {
            Err(reason) => reason,
            Ok(end) if end.result == TurnResult::Unanswered => "plan_model_unavailable",
            Ok(end) if end.result == TurnResult::Failed => "plan_turn_failed",
            Ok(end) if end.text.trim().is_empty() => "plan_empty",
            Ok(end) => {
                brief::write_plan(&brief::plan_path(&root, night), &end.text)?;
                "written"
            }
        };
        // Once per night whatever happened: a planner outage never holds the
        // research lane, which runs its goal turns without a plan.
        store.funnel_plan(night, state, now)?;
        return Ok(done("night_planned", None));
    }
    if let Some(text) = brief::read_plan(&brief::plan_path(&root, night))? {
        brief["night_plan"] = json!({
            "path": format!("plans/{night}.md"),
            "text": text,
            "ideas": brief::idea_files(&root, night)?,
            "use": "This plan is tonight's direction. Read each idea file in full before you write its strategy, implement its rules as written, then hill-climb the best versions on the metrics in your task.",
        });
    }
    // The night ends when the research lane has stopped testing: the
    // configured number of goal turns in a row ran no backtest.
    let tonight = store.funnel(night)?;
    if tonight
        .as_ref()
        .is_some_and(|n| n.idle_goal_turns >= settings.goal.max_idle_turns)
    {
        return Ok(wait("ideas_exhausted"));
    }
    let backtests_before = tonight.as_ref().map_or(0, |n| n.backtests());
    // Tonight's research session already holds the full prompt: a later goal
    // turn gets the task and plan pointers, and reads progress with tools.
    // A turn from before this night's start, such as last night's 02:00
    // turn, does not count.
    if store.goal_turn_since(night_start_ms(now, settings.stop_minute))? {
        brief["continuing"] = json!(true);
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
        let backtests_after = store.funnel(night)?.map_or(0, |n| n.backtests());
        store.funnel_goal_turn_idle(night, backtests_after == backtests_before, now)?;
    }
    Ok(match end {
        Err(reason) => wait(reason),
        // The next step qualifies a goal that this turn met.
        Ok(end) if end.result == TurnResult::Ok => done("goal_step_finished", None),
        Ok(_) => done("goal_turn_failed", None),
    })
}

/// How a confirmed finalist stands on its way to the paper library.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FinalistPromotion {
    /// Confirmed daily-bar finalist already registered in `swing-entries/`.
    SwingRegistered,
    /// Confirmed finalist translated and kept on `quote_replay`.
    QuoteTranslated,
    /// Confirmed finalist still waiting for a `quote_replay` translation on unseen tape.
    AwaitingQuoteTranslation,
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
    /// turn. While bar trials remain below `cap`, a confirmed finalist never
    /// stalls the campaign: a registered swing finalist lets bar research keep
    /// climbing, and a finalist waiting on unseen quote tape tracks that wait
    /// independently while bar trials continue. Once `cap` is spent, a
    /// registered swing or translated finalist completes cleanly while an
    /// untranslated intraday finalist may still spend `TRANSLATION_TRIALS`.
    pub(super) fn after_qualification(
        self,
        state: &'static str,
        promotion: Option<FinalistPromotion>,
    ) -> Option<&'static str> {
        let goal = |reason| {
            Some(if self.goal_met {
                "goal_achieved"
            } else {
                reason
            })
        };
        match state {
            "holdout_passed" if self.trials < self.cap => None,
            "holdout_passed" => match promotion {
                Some(FinalistPromotion::SwingRegistered | FinalistPromotion::QuoteTranslated) => {
                    goal("holdout_passed")
                }
                Some(FinalistPromotion::AwaitingQuoteTranslation) | None => {
                    if self.trials
                        >= self
                            .cap
                            .saturating_add(nivra_core::autoresearch::TRANSLATION_TRIALS)
                    {
                        goal("trial_allowance_spent")
                    } else {
                        None
                    }
                }
            },
            "holdout_finished" => goal("holdout_finished"),
            "qualification_no_finalist" if self.trials >= self.cap => Some("trial_allowance_spent"),
            other => Some(other),
        }
    }
}

/// Inspect whether the campaign's confirmed finalist is already registered in
/// `swing-entries/`, translated on `quote_replay`, or still awaiting quote tape.
pub(super) fn finalist_promotion(
    c: &Config,
    store: &Store,
    campaign: i64,
) -> Result<Option<FinalistPromotion>> {
    let Some(holdout) = store.holdout(campaign)? else {
        return Ok(None);
    };
    if holdout.state != "retired" || holdout.verdict.as_deref() != Some("keep") {
        return Ok(None);
    }
    let Some(finalist) = store.experiment(holdout.finalist)? else {
        return Ok(None);
    };
    if store
        .accepted_quote_child(&finalist.source_blob, &finalist.params_blob)?
        .is_some()
    {
        return Ok(Some(FinalistPromotion::QuoteTranslated));
    }
    let manifest: jobs::BarManifest =
        serde_json::from_slice(&store.object(&finalist.manifest_blob)?)?;
    if manifest.window.unit == nivra_store::market_archive::BarUnit::Day {
        let params: Value = serde_json::from_slice(&store.object(&finalist.params_blob)?)?;
        let strategy_id =
            crate::runtime::strategy_library::strategy_id(&finalist.source_blob, &params)?;
        let library = crate::runtime::strategy_library::Library::at(
            crate::runtime::strategy_library::root(c)?,
        );
        if library.swing_entry(&strategy_id)?.is_some() {
            return Ok(Some(FinalistPromotion::SwingRegistered));
        }
    }
    Ok(Some(FinalistPromotion::AwaitingQuoteTranslation))
}
