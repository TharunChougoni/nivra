//! `nivra agent-turn`: one live lane turn against the current controller state,
//! for the owner to try a model on the VM. Shadow semantics: the book is read
//! only and nothing is executed. The turn's
//! usage is charged to the lane's daily allowance like any other turn.
use super::brief::{self, Brief, Facts, SessionFacts};
use super::lanes::{self, LaneRunner, TurnContext};
use super::protocol::TurnStatus;
use super::service::{LaneBackend, ranking};
use super::tools::lane_definitions;
use super::triggers::{Phase, Trigger, TriggerKind};
use super::{Agent, AgentClient, Lane};
use crate::runtime::planner;
use crate::runtime::{Config, Result, millis, minute, rollover, wide};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::ExitCode;

/// How long a manual desk turn's decision may wait for the controller.
const MANUAL_DECISION_WINDOW_MS: i64 = 15 * 60_000;

#[derive(Clone, Copy, clap::ValueEnum)]
pub(crate) enum LaneArg {
    Desk,
    Research,
    Review,
}

#[derive(clap::Args)]
pub struct Args {
    /// The paper runtime config the controller runs with.
    #[arg(long)]
    config: PathBuf,
    #[arg(long, value_enum)]
    lane: LaneArg,
    /// Give a manual research turn a specific task instead of draining queued requests.
    #[arg(long)]
    research_question: Option<String>,
    /// Print the brief and the published tools; start no agent and call no model.
    #[arg(long)]
    dry: bool,
}

fn turn(args: &Args) -> Result<(bool, Value)> {
    let lane = match args.lane {
        LaneArg::Desk => Lane::Desk,
        LaneArg::Research => Lane::Research,
        LaneArg::Review => Lane::Review,
    };
    let question = args.research_question.as_deref().map(str::trim);
    if question.is_some_and(|question| {
        lane != Lane::Research || question.is_empty() || question.len() > 2048
    }) {
        return Err("agent_research_question_invalid".into());
    }
    let c = Config::read(&args.config)?;
    c.validate()?;
    let _lock = if args.dry {
        None
    } else {
        Some(rollover::controller_lock(&c)?)
    };
    let c = rollover::current(&c)?;
    let cfg = c.planner()?.ok_or("planner_config_missing")?;
    let settings = cfg.agent.clone().ok_or("agent_settings_missing")?;
    settings.lane(lane)?;
    let db = crate::runtime::open_book_current_read_only(&c.directory.join("paper.sqlite"))?;
    let portfolio = wide::stored_portfolio(&db, &c)?.ok_or("agent_turn_book_unavailable")?;
    let instruments = wide::history_instruments(&c)?;
    let now = millis();
    let live = match cfg.discovery.as_ref() {
        Some(discovery) => {
            let scanner = wide::read_scanner(&c.directory)
                .ok()
                .flatten()
                .unwrap_or_default();
            ranking(&crate::runtime::discovery::project(
                &scanner,
                &instruments,
                discovery,
                now,
            ))
        }
        None => Vec::new(),
    };
    let triggers = [Trigger::new(TriggerKind::Schedule, "agent_turn", now)];
    let memory = lanes::memory(&c, lane);
    let facts = Facts {
        session: SessionFacts {
            date: c.session.to_string(),
            phase: Phase::at(
                minute(now),
                c.execution.session_start_minute,
                settings.triggers().desk.pre_close_minute,
                c.execution.session_end_minute,
                false,
            ),
            minute: minute(now),
            now_ms: now,
        },
        portfolio: &portfolio,
        ranking: &live,
        memory: memory.as_ref(),
        execution: "shadow_never_executed",
        regime: None,
    };
    let lane_settings = settings.lane(lane)?;
    let spent = lanes::spend(&c).remove(lane.as_str()).unwrap_or_default();
    let budget = brief::budget(
        lane,
        &spent,
        lane_settings.daily_calls,
        lane_settings.daily_cost_usd,
    );
    let task = match lane {
        Lane::Desk => json!({"kind":"schedule","reason":"agent_turn"}),
        Lane::Research => match question {
            Some(question) => json!({"kind":"manual","question":question}),
            None => json!({"kind":"manual"}),
        },
        Lane::Review => json!({"kind":"review","session":c.session.to_string()}),
    };
    let mut brief = Brief::build(&facts, budget, task, &triggers)?;
    if lane == Lane::Desk {
        brief.strategies = brief::strategy_facts(&db, &c, &cfg, &portfolio, now)?;
        brief.execution_refusals = wide::recent_refusals(&db, brief::MAX_REFUSALS)?;
    }
    if args.dry {
        let tools: Vec<Value> = lane_definitions(
            &cfg,
            lane,
            lane == Lane::Desk && settings.lanes.contains_key(&Lane::Research),
        )?
        .into_iter()
        .map(|tool| tool["name"].clone())
        .collect();
        return Ok((
            true,
            json!({"lane":lane,"model":lane_settings.model,"tools":tools,
            "brief":serde_json::from_str::<Value>(&brief.render()?)?}),
        ));
    }
    if lane == Lane::Review
        && (!portfolio.closed || !lanes::sealed_review_source(&c, &c.directory, c.session))
    {
        return Err("agent_review_requires_sealed_report".into());
    }
    let (bundle, _) = planner::call_time_input(&c, &cfg, &portfolio, &instruments, &db, &|| now)?;
    let mut context = TurnContext {
        bundle,
        backend: Box::new(LaneBackend(None)),
        web: Box::new(crate::runtime::web_tools::Network),
    };
    let spawn_settings = settings.clone();
    let mut agent = Agent::new(Box::new(move || AgentClient::spawn(&spawn_settings, &[])));
    let clock = millis;
    let mut runner = LaneRunner::new(&mut agent, &settings, &c, &cfg, &clock);
    // A manual desk turn's choice reaches the book like any other: as a
    // pending decision the running controller applies or refuses.
    if lane == Lane::Desk {
        runner.decisions = Some(super::mailbox::DecisionTerms {
            job_id: None,
            trigger: "schedule".into(),
            menu_sha256: None,
            generations: super::mailbox::DecisionTerms::read_generations(Some(&db))?,
            valid_until_ms: now.saturating_add(MANUAL_DECISION_WINDOW_MS),
        });
    }
    let trigger = json!({"kind":"schedule","reason":"agent_turn","triggers":triggers});
    let turns = match lane {
        Lane::Desk => vec![runner.desk(trigger, brief, &mut context)?],
        Lane::Research if question.is_none() && !runner.requests.queued(now, 1)?.is_empty() => {
            runner.research_requests(&trigger, &brief, &mut context)?
        }
        Lane::Research => {
            vec![runner.turn(lane, trigger, json!(brief.render()?), &mut context)?]
        }
        Lane::Review => {
            if spent.calls >= lane_settings.daily_calls
                || spent.cost_usd >= lane_settings.daily_cost_usd
            {
                return Err("agent_budget_exhausted".into());
            }
            if !lanes::claim(&c, lanes::REVIEW_MARKER, &format!("agent_turn:{now}"))? {
                return Err("agent_review_already_ran".into());
            }
            vec![runner.review(trigger, &brief, &mut context)?]
        }
    };
    drop(runner);
    agent.shutdown()?;
    let ok = !turns.is_empty()
        && turns
            .iter()
            .all(|turn| turn.outcome.status == TurnStatus::Ok);
    Ok((
        ok,
        crate::runtime::transcript::redact(
            &json!({"lane":lane,"execution":"shadow_never_executed","turns":turns.iter().map(|turn| json!({
        "turn_id":turn.outcome.id,"status":turn.outcome.status,"error":turn.outcome.error,
        "model":turn.outcome.model,"provider":turn.outcome.provider,"usage":turn.outcome.usage,
        "cost_usd":turn.outcome.usage.cost_usd,"elapsed_ms":turn.outcome.elapsed_ms,
        "tool_calls":turn.outcome.tool_calls,"text":turn.outcome.text,
        "session_file":turn.outcome.session_file
    })).collect::<Vec<_>>()}),
        ),
    ))
}

pub fn run(args: Args) -> ExitCode {
    match turn(&args) {
        Ok((ok, report)) => {
            println!("{report}");
            if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(error) => {
            eprintln!(
                "agent_turn_failed: {}",
                crate::runtime::harness::failure_reason(error.as_ref())
            );
            ExitCode::FAILURE
        }
    }
}
