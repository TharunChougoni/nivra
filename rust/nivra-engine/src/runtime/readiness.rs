//! Bounded, read-only model readiness projection for the next paper session.
use super::agent::{AgentSettings, JournaledTurn, Lane};
use super::*;
use serde_json::{Value, json};

fn pi_runtime_issue(settings: &AgentSettings) -> Option<&'static str> {
    if !fs::metadata(&settings.node)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    {
        return Some("agent_node_unavailable");
    }
    if !settings.entry.is_file() {
        return Some("agent_entry_unavailable");
    }
    if !settings.agent_dir.is_dir() {
        return Some("agent_directory_unavailable");
    }
    if settings.prompts.as_ref().is_some_and(|path| !path.is_dir()) {
        return Some("agent_prompts_unavailable");
    }
    None
}

/// A lane's status from its latest turn this session: a clean OK turn is
/// ready; a failed, refused, aborted or fallen-back turn is degraded.
fn turn_status(turn: &JournaledTurn) -> (&'static str, String) {
    match (turn.status.as_str(), &turn.fallback) {
        ("ok", None) => ("ready", "agent_turn_ok".into()),
        ("ok", Some(_)) => ("degraded", "agent_fallback_used".into()),
        (status, _) => (
            "degraded",
            error_code(turn).map_or_else(|| format!("agent_turn_{status}"), str::to_owned),
        ),
    }
}

/// The turn's error when it is a reason code. Provider messages can carry
/// free text, so readiness never repeats them.
fn error_code(turn: &JournaledTurn) -> Option<&str> {
    turn.error.as_deref().filter(|error| {
        !error.is_empty()
            && error.len() <= 64
            && error.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"_:".contains(&byte)
            })
    })
}

fn turn_evidence(turn: &JournaledTurn) -> Value {
    json!({"turn_id":turn.turn_id,"at_ms":turn.at_ms,"status":turn.status,"error":error_code(turn),
    "fallback":turn.fallback.as_ref().map(|fallback| json!({
        "from":fallback.from,"to":fallback.to,"reason":fallback.reason
    }))})
}

fn pi_report(c: &Config, settings: &AgentSettings, session: NaiveDate) -> Value {
    let runtime_issue = pi_runtime_issue(settings);
    let current = session == c.session;
    let spend = current.then(|| super::agent::read_spend(c));
    let (usage, usage_issue) = match &spend {
        Some(Ok(by_lane)) => (json!({"status":"reported","used":by_lane}), None),
        Some(Err(_)) => (
            json!({"status":"unavailable","reason":"agent_usage_unavailable"}),
            Some("agent_usage_unavailable"),
        ),
        None => (
            json!({"status":"unknown","reason":"future_session_namespace_not_created"}),
            None,
        ),
    };
    let turns = current.then(|| super::agent::latest_turns(c));
    let journal = match &turns {
        Some(Ok(_)) => json!({"status":"reported"}),
        Some(Err(_)) => json!({"status":"unavailable","reason":"agent_turns_unreadable"}),
        None => json!({"status":"unknown","reason":"future_session_namespace_not_created"}),
    };
    let mut portfolio = ("blocked", "agent_desk_lane_required".to_owned());
    let mut roles = Vec::new();
    for (lane, lane_settings) in &settings.lanes {
        let spent = match &spend {
            Some(Ok(by_lane)) => Some(by_lane.get(lane.as_str()).cloned().unwrap_or_default()),
            _ => None,
        };
        let issue = runtime_issue.or(usage_issue).or_else(|| {
            spent.as_ref().and_then(|spent| {
                if !spent.cost_usd.is_finite() || spent.cost_usd < 0.0 {
                    Some("agent_usage_unavailable")
                } else if spent.calls >= lane_settings.daily_calls
                    || spent.cost_usd >= lane_settings.daily_cost_usd
                {
                    Some("daily_budget_exhausted")
                } else {
                    None
                }
            })
        });
        // No evidence means unknown: configuration alone never makes a lane ready.
        let last = match &turns {
            Some(Ok(latest)) => latest.get(lane.as_str()),
            _ => None,
        };
        let (status, reason) = match (issue, &turns, last) {
            (Some(issue), _, _) => ("blocked", issue.to_owned()),
            (None, Some(Err(_)), _) => ("unknown", "agent_turns_unreadable".to_owned()),
            (None, _, Some(turn)) => turn_status(turn),
            (None, _, None) => ("unknown", "agent_provider_not_checked".to_owned()),
        };
        if *lane == Lane::Desk {
            portfolio = (status, reason.clone());
        }
        roles.push(json!({
            "role":lane.as_str(),"enabled":true,"model":lane_settings.model.id,
            "transport":"pi","provider":lane_settings.model.provider,
            "status":status,"reason":reason,
            "last_turn":last.map(turn_evidence),
            // Stored-credential presence is the pi preflight's check at service
            // start; readiness never reads credentials.
            "credential_check":{"status":"not_checked","reason":"agent_provider_not_checked"},
            "daily_call_budget":lane_settings.daily_calls,"budget_unit":"request",
            "daily_cost_usd":lane_settings.daily_cost_usd,
            "current_usage":spent.as_ref().map(|spent| spent.calls),
            "current_cost_usd":spent.as_ref().map(|spent| spent.cost_usd),
            "remaining_current":spent.as_ref().map(|spent| lane_settings.daily_calls.saturating_sub(spent.calls)),
            "remaining_cost_usd":spent.as_ref().map(|spent| (lane_settings.daily_cost_usd - spent.cost_usd).max(0.0))
        }));
    }
    json!({"status":format!("model_roles_{}", portfolio.0),
        "reason":portfolio.1,"harness":"pi",
        "planner_enabled":true,"roles":roles,"current_usage":usage,"turn_journal":journal,
        "runtime":{"status":if runtime_issue.is_some() {"blocked"} else {"present"},"reason":runtime_issue}})
}

/// Returns a redacted preflight for the configured next session. No provider
/// calls, refresh, journal mutation, or account payload is used.
pub(super) fn report(c: &Config, now_ms: i64) -> Result<Value> {
    let clock =
        nivra_core::time::ist_datetime(now_ms).ok_or_else(|| Fail::new("readiness_clock_range"))?;
    let today = clock.date_naive();
    let today_hours = c
        .calendar_at(today)?
        .hours(nivra_core::time::ExchangeDate::parse(&today.to_string())?)?;
    let target_day = if today_hours.is_some_and(|(_, close)| {
        chrono::NaiveTime::parse_from_str(&close.to_string(), "%H:%M:%S%.f")
            .is_ok_and(|close| clock.time() >= close)
    }) {
        today
            .succ_opt()
            .ok_or_else(|| Fail::new("session_date_range"))?
    } else {
        today
    };
    let (session, previous) = c.next_sessions(target_day)?;
    let hours = c
        .calendar_at(session)?
        .hours(nivra_core::time::ExchangeDate::parse(&session.to_string())?)?
        .ok_or_else(|| Fail::new("target_session_not_trading"))?;
    let start = DateTime::parse_from_str(
        &format!("{session} {}+05:30", hours.0),
        "%Y-%m-%d %H:%M:%S%:z",
    )
    .map_err(|_| Fail::new("target_session_time_invalid"))?;
    let close = DateTime::parse_from_str(
        &format!("{session} {}+05:30", hours.1),
        "%Y-%m-%d %H:%M:%S%:z",
    )
    .map_err(|_| Fail::new("target_session_time_invalid"))?;
    let mut research = json!({"status":"disabled","reason":"research_tools_not_configured"});
    let mut report = match c.planner.as_ref() {
        None => blocked("planner_config_missing"),
        Some(_) => match c.planner().map(Option::unwrap_or_default) {
            Ok(cfg) if cfg.uses_pi_paper() => {
                if let Some(settings) = cfg.research_tools.as_ref() {
                    research = super::harness::research_status(settings);
                }
                match cfg.agent.as_ref() {
                    Some(settings) => pi_report(c, settings, session),
                    None => blocked("agent_settings_missing"),
                }
            }
            Ok(_) => blocked("pi_paper_config_required"),
            Err(_) => blocked("planner_config_invalid"),
        },
    };
    report["target_session"] = json!(session);
    report["previous_session"] = json!(previous);
    report["opens_at"] = json!(start);
    report["closes_at"] = json!(close);
    report["research"] = research;
    report["future_usage"] =
        json!({"status":"unknown","reason":"future_session_namespace_not_created"});
    Ok(report)
}

fn blocked(reason: &str) -> Value {
    json!({"status":"model_roles_blocked","reason":reason,"harness":"pi","planner_enabled":false,
        "roles":[],"current_usage":{"status":"unknown","reason":reason}})
}

// The dashboard snapshot nests the model report. Only older snapshots without
// a models member may use the legacy top-level field; malformed/new reports
// must never become ready through a stale legacy value. History is independent.
fn models_ready(snapshot: &Value) -> bool {
    let status = match snapshot.get("models") {
        Some(models) => &models["status"],
        None => &snapshot["model_status"],
    };
    status == "model_roles_ready"
}

pub(super) fn snapshot_for_config(c: &Config, now_ms: i64) -> Result<Value> {
    let current = rollover::current(c)?;
    let pending_fresh = (!current.directory.join("paper.sqlite").exists())
        .then(|| rollover::pending_fresh_book(&current))
        .transpose()?
        .flatten();
    let models = report(&current, now_ms)?;
    let history = (|| -> Result<Value> {
        let target: NaiveDate = serde_json::from_value(models["target_session"].clone())?;
        let (instruments, universe_session) = wide::history_instruments_with_session(&current)?;
        let mut future = current.clone();
        future.session = target;
        future.previous_session = current.next_sessions(target)?.1;
        let at =
            DateTime::parse_from_rfc3339(&format!("{target}T08:30:00+05:30"))?.timestamp_millis();
        let request = wide::preparation_request(
            &future,
            &instruments,
            at,
            preparation::PreparationWindow::PreOpen,
        )?;
        let coverage = preparation::coverage_report(
            &request.config,
            &instruments,
            &request.required_sessions,
            target,
            request.previous_session,
        );
        let mut value = serde_json::to_value(coverage)?;
        value["universe_session"] = json!(universe_session);
        Ok(value)
    })()
    .unwrap_or_else(|_| json!({"status":"UNKNOWN","reason":"history_or_universe_unavailable"}));
    let portfolio = match &pending_fresh {
        Some(_) => wide::pending_fresh_portfolio(&current, now_ms)?,
        None => {
            let (_, body) = rollover::bound_state(&current)?;
            serde_json::from_str(&body)?
        }
    };
    Ok(wide::readiness_snapshot_for(
        &current,
        &portfolio,
        now_ms,
        &history,
        pending_fresh.as_ref().map(|p| p.predecessor_session),
    ))
}

/// CLI entry point for a read-only readiness preview with an injectable clock.
pub fn entry(path: &Path, now_ms: i64) -> ExitCode {
    let result = (|| -> Result<Value> {
        let bytes = crate::read_bounded(path, crate::runtime::config::CONFIG_MAX_BYTES)
            .map_err(|_| Fail::new("config_unreadable"))?;
        let c: Config = serde_json::from_slice(&bytes).map_err(|_| Fail::new("config_invalid"))?;
        c.validate()?;
        snapshot_for_config(&c, now_ms)
    })();
    match result {
        Ok(value) => {
            let ready = models_ready(&value);
            println!("{}", value);
            if ready {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(error) => {
            println!(
                "{}",
                json!({"status":"blocked","reason":failure_code(error.as_ref())})
            );
            ExitCode::FAILURE
        }
    }
}
