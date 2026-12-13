//! `nivra research-loop`: the off-hours entry point the systemd timer runs,
//! plus status and backup. It runs the same coordinator as the controller,
//! against the last sealed session, under the same lease.
use super::coordinator::{Step, StepReport, TurnEnd, TurnPlan, TurnResult, Turns, status, step};
use super::{enabled, open};
use crate::runtime::agent::lanes::{LaneRunner, TurnContext};
use crate::runtime::agent::protocol::TurnStatus;
use crate::runtime::agent::service::LaneBackend;
use crate::runtime::agent::{Agent, AgentClient, Lane};
use crate::runtime::planner::PlannerConfig;
use crate::runtime::{Config, Result, millis, rollover};
use chrono::NaiveDate;
use serde_json::json;
use std::path::PathBuf;
use std::process::ExitCode;

/// Runs a step's turns on the pi agent through the lane runner.
pub(crate) struct RunnerTurns<'r, 'a> {
    pub runner: &'r mut LaneRunner<'a>,
    pub context: &'r mut TurnContext,
}

impl Turns for RunnerTurns<'_, '_> {
    fn run(&mut self, plan: &TurnPlan) -> Result<TurnEnd> {
        let turn = self.runner.autonomous_turn(plan, self.context)?;
        Ok(TurnEnd {
            result: match turn.outcome.status {
                TurnStatus::Ok => TurnResult::Ok,
                TurnStatus::Error if turn.outcome.tool_calls.is_empty() => TurnResult::Unanswered,
                TurnStatus::Error | TurnStatus::Aborted => TurnResult::Failed,
            },
            calls: turn.outcome.usage.calls,
            cost_usd: turn.outcome.usage.cost_usd,
            skill_verdicts: turn.skill_verdicts,
            text: turn.outcome.text,
        })
    }
}

/// Where the loop stands against the exchange calendar: whether today has a
/// session, whether it is sealed and which session the scoreboard grades.
pub(crate) fn calendar(c: &Config, now: i64) -> (bool, bool, NaiveDate) {
    let today = nivra_core::time::ist_date(now);
    let trading_today = c.is_trading_day(today).unwrap_or(false);
    let sealed = crate::runtime::agent::lanes::sealed_review_source(c, &c.directory, c.session);
    let sealed_today = sealed && c.session == today;
    let last_sealed = if sealed {
        c.session
    } else {
        c.previous_session
    };
    (trading_today, sealed_today, last_sealed)
}

/// the active universe. Falls back to the archive's bar watermark when no
/// cached universe is available yet.
pub(crate) fn archive_covers(c: &Config, day: NaiveDate) -> Result<bool> {
    let archive = c.market_archive.as_ref().ok_or("archive_config_missing")?;
    let mut db = crate::runtime::market_archive::connect(archive)?;
    if nivra_store::market_archive::last_daily_bar_day(&mut db)?.is_none_or(|last| last < day) {
        return Ok(false);
    }
    let Ok(instruments) = crate::runtime::wide::history_instruments(c) else {
        return Ok(true);
    };
    if instruments.is_empty() {
        return Ok(true);
    }
    let keys: Vec<&str> = instruments.iter().map(|i| i.key.as_str()).collect();
    let rows = nivra_store::market_archive::daily_coverage(&mut db, &keys, &[day], true)?;
    let mut observed = 0usize;
    let mut retryable_missing = 0usize;
    for row in rows {
        observed += row.observed as usize;
        let covered = row.covered_empty + row.excluded;
        retryable_missing += row.missing.len().saturating_sub(covered);
    }
    let allowed_missing = c
        .history_preparation_max_fetch_failures
        .min(instruments.len() / 20);
    Ok(observed > 0 && retryable_missing <= allowed_missing)
}

/// The host is short of memory: the loop yields before it starts work.
pub(crate) fn host_pressure() -> bool {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("MemAvailable:"))
                .and_then(|rest| {
                    rest.trim()
                        .trim_end_matches("kB")
                        .trim()
                        .parse::<u64>()
                        .ok()
                })
        })
        .is_some_and(|kib| kib < 160 * 1024)
}

#[derive(clap::Args)]
pub struct Args {
    /// The paper runtime config the controller runs with.
    #[arg(long)]
    config: PathBuf,
    #[command(subcommand)]
    action: Action,
}

#[derive(clap::Subcommand)]
enum Action {
    /// Step the loop back to back until it waits or `--max-minutes` pass.
    Tick {
        #[arg(long, default_value_t = 25)]
        max_minutes: u64,
    },
    /// Print the loop state the dashboard shows.
    Status,
    /// Copy research.sqlite and every object it references to a new directory.
    Backup {
        #[arg(long)]
        to: PathBuf,
    },
    /// Check a backup or a research root: every referenced object matches its digest.
    Verify {
        #[arg(long)]
        root: PathBuf,
    },
    /// Back up and migrate research.sqlite in place to the v3 five-arena schema.
    Migrate,
}

fn load(args: &Args) -> Result<(Config, PlannerConfig)> {
    let c = Config::read(&args.config)?;
    c.validate()?;
    let c = rollover::current(&c)?;
    let cfg = c.planner()?.ok_or("planner_config_missing")?;
    Ok((c, cfg))
}

/// The notices an earlier step could not hand to the alert store. Every tick
/// makes one bounded attempt, so a refused notice is retried whether or not
/// this tick runs a step. A failed attempt stays in the outbox with its
/// backoff.
fn deliver_notices(c: &Config) {
    if crate::alert::deliver_due(c.alert_webhook_file.as_deref()).is_err() {
        crate::runtime::diagnostics::note(
            &c.directory,
            millis(),
            "failure",
            json!({"stage":"research_loop_alert_delivery","reason":"alert_delivery_unavailable"}),
        );
    }
}

/// When the off-hours timer has nothing to do because the night has not
/// opened: the session's own close plus the configured delay.
pub(super) fn overnight_wait(c: &Config, cfg: &PlannerConfig, now: i64) -> Result<Option<i64>> {
    let (trading_today, _, _) = calendar(c, now);
    super::close_delay_wait(c, cfg, trading_today, now)
}

fn tick(c: &Config, cfg: &PlannerConfig, max_minutes: u64) -> Result<Vec<StepReport>> {
    let settings = cfg.agent.clone().ok_or("agent_settings_missing")?;
    settings.lane(Lane::Research)?;
    if !c.directory.join("paper.sqlite").exists() && rollover::pending_fresh_book(c)?.is_none() {
        return Err("paper_book_missing".into());
    }
    let mut context = TurnContext {
        bundle: json!({}),
        backend: Box::new(LaneBackend(None)),
        web: Box::new(crate::runtime::web_tools::Network),
    };
    let spawn = settings.clone();
    let mut agent = Agent::new(Box::new(move || AgentClient::spawn(&spawn, &[])));
    let clock = millis;
    let owner = format!("timer:{}", std::process::id());
    let deadline = millis().saturating_add((max_minutes.clamp(1, 600) * 60_000) as i64);
    let mut reports = Vec::new();
    {
        let mut runner = LaneRunner::new(&mut agent, &settings, c, cfg, &clock);
        while millis() < deadline {
            let (_, sealed_today, last_sealed) = calendar(c, millis());
            let report = step(&mut Step {
                c,
                cfg,
                owner: &owner,
                clock: &clock,
                turns: &mut RunnerTurns {
                    runner: &mut runner,
                    context: &mut context,
                },
                stop: &host_pressure,
                runner: &super::runner::Archive,
                sealed_today,
                last_sealed,
            })?;
            let progressed = report.progressed();
            reports.push(report);
            // The timer has no sender worker, so each pass makes one bounded
            // delivery attempt for whatever the outbox holds. That retries a
            // receiver that refused an earlier tick's notice, whether or not
            // this pass had a new incident to queue. A failed attempt stays in
            // the outbox with its backoff, so the tick keeps going.
            deliver_notices(c);
            if !progressed {
                break;
            }
        }
    }
    agent.shutdown()?;
    Ok(reports)
}

pub fn run(args: Args) -> ExitCode {
    let result = (|| -> Result<serde_json::Value> {
        let (c, cfg) = load(&args)?;
        Ok(match &args.action {
            Action::Tick { max_minutes } => {
                if enabled(&cfg).is_none() {
                    json!({"status":"disabled"})
                } else if rollover::controller_lock(&c).is_err() {
                    // The controller runs the loop itself while it is up.
                    json!({"status":"skipped","reason":"controller_running"})
                } else if let Some(opens_at) = overnight_wait(&c, &cfg, millis())? {
                    // Before the night opens there is no step, so no book is
                    // opened and no agent is spawned. The wait is the schedule,
                    // so it queues no notice; a notice an earlier step could not
                    // hand over is still retried here.
                    deliver_notices(&c);
                    json!({"status":"waiting","reason":"waiting_for_close_delay",
                        "next_work_ms":opens_at})
                } else {
                    json!({"steps":tick(&c, &cfg, *max_minutes)?})
                }
            }
            Action::Status => status(&c, &cfg, millis()),
            Action::Backup { to } => json!({"backup":open(&c)?.backup(to)?}),
            Action::Verify { root } => {
                json!({"verified":nivra_store::research_memory::verify(root)?})
            }
            Action::Migrate => {
                let arenas = super::open_arena(&c)?;
                let mut rows = Vec::new();
                for arena in nivra_core::research::ArenaId::ALL {
                    let (n, prior) = arenas.arena_ledger(arena)?;
                    rows.push(
                        json!({"arena":arena,"lifetime_trials":n,"prior_effective_trials":prior}),
                    );
                }
                json!({"status":"migrated","schema_version":7,"arenas":rows})
            }
        })
    })();
    match result {
        Ok(value) => {
            println!("{value}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!(
                "research_loop_failed: {}",
                crate::runtime::harness::failure_reason(error.as_ref())
            );
            ExitCode::FAILURE
        }
    }
}
