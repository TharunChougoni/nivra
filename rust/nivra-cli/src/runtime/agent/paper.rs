//! The controller's only path from a completed pi decision to the paper head.
use super::Lane;
use crate::runtime::{
    Config, Connection, LIVE_ENABLED, Result, decision, digest, planner, redecision,
};
use nivra_core::execution::{Instrument, Portfolio};
use serde_json::{Value, json};

pub(crate) fn initialize(
    db: &mut Connection,
    c: &Config,
    cfg: &planner::PlannerConfig,
    p: &Portfolio,
    now: i64,
) -> Result<()> {
    if LIVE_ENABLED || c.strategy != "model_planner_v1" || !cfg.uses_pi_paper() {
        return Err("agent_paper_book_required".into());
    }
    if redecision::initialize(db, c, p, Some(cfg), now)? {
        redecision::decision_startup_check(db, c, cfg)?;
    }
    Ok(())
}

fn current_policy(c: &Config, cfg: &planner::PlannerConfig) -> Result<()> {
    let path = c
        .planner_config
        .as_deref()
        .ok_or("agent_paper_policy_missing")?;
    let current = planner::PlannerConfig::load_for_session(path, c.session)
        .map_err(|_| "agent_paper_policy_unavailable")?;
    if !current.uses_pi_paper() || planner::policy_bytes(&current)? != planner::policy_bytes(cfg)? {
        return Err("agent_paper_policy_changed".into());
    }
    Ok(())
}

fn in_window(c: &Config, cfg: &planner::PlannerConfig, p: &Portfolio, now: i64) -> Result<()> {
    if LIVE_ENABLED
        || c.strategy != "model_planner_v1"
        || !cfg.uses_pi_paper()
        || !p.model_led
        || p.stopped
        || p.closed
        || p.halted
        || !decision::in_window(c, now)
        || !c
            .calendar_at(c.session)?
            .is_open(nivra_core::time::Timestamp::from_epoch_millis(now)?)?
    {
        return Err("agent_paper_outside_session".into());
    }
    Ok(())
}

/// Reserve the exact evidence and model before sending the worker a decision.
pub(super) fn reserve(
    db: &mut Connection,
    c: &Config,
    cfg: &planner::PlannerConfig,
    p: &Portfolio,
    now: i64,
    input: &Value,
    triggered_by: Value,
) -> Result<Option<redecision::Claim>> {
    in_window(c, cfg, p, now)?;
    current_policy(c, cfg)?;
    let lane = cfg
        .agent
        .as_ref()
        .ok_or("agent_settings_missing")?
        .lane(Lane::Fno)?;
    let deadline = now
        .checked_add(i64::try_from(lane.turn_timeout_ms)?)
        .ok_or("agent_paper_deadline_invalid")?;
    let mut trigger = json!({
        "kind":"pi_decision",
        "observed_ms":now,
        "triggered_by":{
            "kind":triggered_by["kind"],
            "reason":triggered_by["reason"],
            "sha256":digest(&serde_json::to_vec(&triggered_by)?)
        },
        "policy_sha256":digest(&planner::policy_bytes(cfg)?),
        "input_sha256":digest(&serde_json::to_vec(input)?),
        "model":lane.model.id,
        "provider":lane.model.provider,
    });
    if let Some(fallback) = &lane.fallback {
        trigger["fallback"] = json!({"model":fallback.id,"provider":fallback.provider});
    }
    redecision::reserve_pi(db, c, cfg, p, now, deadline, trigger)
}

pub(super) fn turn_id(claim: &redecision::Claim) -> String {
    format!("decision-{}", claim.id)
}

pub(crate) fn refuse(
    db: &mut Connection,
    c: &Config,
    claim: &redecision::Claim,
    reason: &str,
) -> Result<()> {
    redecision::settle_pi(db, c, claim, Err(reason))
}

pub(super) fn failure_reason(error: &(dyn std::error::Error + 'static)) -> String {
    let reason = error.to_string();
    if reason.starts_with("agent_paper_")
        && reason.len() <= 96
        && reason
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
    {
        reason
    } else {
        "agent_paper_commit_refused".to_owned()
    }
}

pub(super) struct Completed<'a> {
    pub turn_id: &'a str,
    pub provider: &'a str,
    pub model: &'a str,
    pub proposal: &'a Value,
    pub input: &'a Value,
}

pub(super) fn commit(
    context: &mut decision::Context<'_>,
    c: &Config,
    cfg: &planner::PlannerConfig,
    claim: &redecision::Claim,
    completed: Completed<'_>,
    now: i64,
) -> Result<Value> {
    in_window(c, cfg, context.portfolio, now)?;
    current_policy(c, cfg)?;
    if now < claim.started_ms || now > claim.deadline_ms {
        return Err("agent_paper_decision_expired".into());
    }
    if redecision::portfolio_hash(context.portfolio)? != claim.portfolio_hash {
        return Err("agent_paper_portfolio_changed".into());
    }
    let hash = digest(&serde_json::to_vec(completed.input)?);
    if completed.turn_id != turn_id(claim)
        || ![&claim.trigger, &claim.trigger["fallback"]]
            .iter()
            .any(|bound| {
                bound["provider"] == completed.provider && bound["model"] == completed.model
            })
        || claim.trigger["input_sha256"] != hash
        || claim.trigger["policy_sha256"] != digest(&planner::policy_bytes(cfg)?)
    {
        return Err("agent_paper_turn_binding_invalid".into());
    }
    let allowlist: Vec<Instrument> = serde_json::from_value(completed.input["allowlist"].clone())
        .map_err(|_| "agent_paper_instrument_revision_invalid")?;
    if allowlist
        .iter()
        .any(|instrument| !context.instruments.contains(instrument))
    {
        return Err("agent_paper_instrument_revision_changed".into());
    }
    let (redacted, findings) = crate::runtime::transcript::redact_with_findings(completed.proposal);
    if redacted != *completed.proposal {
        crate::runtime::diagnostics::secret_guard(
            &c.directory,
            now,
            "decision_plan",
            "blocked",
            Some(completed.turn_id),
            &findings,
        );
        return Err("agent_paper_output_secret_refused".into());
    }
    let raw = completed.proposal.to_string();
    let verdicts = planner::validate_for_decision(&raw, context.portfolio, &allowlist, now)?;
    if verdicts
        .iter()
        .filter_map(|verdict| verdict.action.as_ref())
        .any(|action| {
            matches!(action.side, planner::PlanSide::Buy)
                && nivra_core::market::Segment::from_key(&action.instrument_key)
                    == Some(nivra_core::market::Segment::NseFo)
                && !planner::option_entry_bound(
                    c,
                    context.portfolio,
                    completed.input,
                    &action.instrument_key,
                )
        })
    {
        return Err("agent_paper_option_terms_changed".into());
    }
    let plan = json!({
        "decision_id":format!("owner-{}",completed.turn_id),
        "decision_turn_id":completed.turn_id,
        "decision_owner":"pi",
        "attempt_id":claim.id,
        "provider":completed.provider,
        "model_id":completed.model,
        "session_binding":claim.binding,
        "portfolio_revision":claim.portfolio_hash,
        "policy_sha256":claim.trigger["policy_sha256"],
        "profile_sha256":claim.trigger["profile_sha256"],
        "input_hash":hash,
        "input":completed.input,
        "parsed_plan":completed.proposal,
        "raw_output":raw,
        "latency_ms":now.saturating_sub(claim.started_ms),
        "valid_until_ms":claim.deadline_ms,
        "verdicts":verdicts,
        "fake":false,
        "dry_run":false,
    });
    redecision::settle_pi(
        context.db,
        c,
        claim,
        Ok((cfg, context.portfolio, &plan, now)),
    )?;
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{Quote, open_book, wide};
    use nivra_core::finance::Price;
    use std::collections::BTreeMap;

    #[test]
    fn pi_claim_activates_only_through_fresh_paper_quote_execution() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = crate::runtime::tests::config(dir.path());
        let mut settings = super::super::tests::settings(10, 10.0);
        settings.mode = super::super::AgentMode::Paper;
        settings.lanes.get_mut(&Lane::Fno).unwrap().fallback = Some(super::super::ModelSpec {
            provider: "mistral".into(),
            id: "deepseek-v4-1-flash-1017".into(),
            thinking: Some("high".into()),
        });
        let cfg = planner::PlannerConfig {
            enabled: true,
            agent: Some(settings),
            ..Default::default()
        };
        let path = dir.path().join("planner.json");
        std::fs::write(&path, serde_json::to_vec(&cfg).unwrap()).unwrap();
        c.planner_config = Some(path);
        let cfg = planner::PlannerConfig::load_for_session(
            c.planner_config.as_deref().unwrap(),
            c.session,
        )
        .unwrap();
        let at = chrono::DateTime::parse_from_rfc3339("2026-10-16T09:15:00+05:30")
            .unwrap()
            .timestamp_millis();
        let mut db = open_book(&c).unwrap();
        wide::ensure_actions(&db).unwrap();
        let mut p = wide::load_wide(&mut db, &c).unwrap();
        let instrument = Instrument {
            etf: false,
            key: "NSE_EQ|INE000000001".into(),
            symbol: "PAPER".into(),
            tick: Price::parse("0.05").unwrap(),
            series: "EQ".into(),
        };
        let instruments = std::slice::from_ref(&instrument);
        let input = json!({"allowlist":instruments});
        let proposal = json!({
            "actions":[{
                "instrument_key":instrument.key,"side":"buy","units":2,
                "max_price":"101","rationale":"fixture",
                "exit_intent":{"target":"110","stop":"90"}
            }],
            "stance":"long",
            "notes":""
        });
        let lane = cfg.agent.as_ref().unwrap().lane(Lane::Fno).unwrap();
        let (primary, fallback) = (&lane.model, lane.fallback.as_ref().unwrap());
        initialize(&mut db, &c, &cfg, &p, at).unwrap();
        assert!(redecision::has_pi_authority(&db, &c).unwrap());
        let mut decision_id = String::new();
        // Either the primary or the configured fallback may answer the claim.
        for (offset, age, expected, model) in [
            (0, 2_001, "execution_gate_rejected", primary),
            (5_000, 2_000, "filled", fallback),
        ] {
            let now = at + offset;
            let claim = reserve(&mut db, &c, &cfg, &p, now, &input, json!({}))
                .unwrap()
                .unwrap();
            assert!(redecision::pending_attempt(&db).unwrap());
            let turn_id = turn_id(&claim);
            let result = |id| Completed {
                turn_id: &turn_id,
                provider: &model.provider,
                model: id,
                proposal: &proposal,
                input: &input,
            };
            let mut context = decision::Context {
                db: &mut db,
                portfolio: &p,
                instruments,
            };
            assert_eq!(
                commit(&mut context, &c, &cfg, &claim, result("foreign-model"), now)
                    .unwrap_err()
                    .to_string(),
                "agent_paper_turn_binding_invalid"
            );
            let committed = commit(&mut context, &c, &cfg, &claim, result(&model.id), now).unwrap();
            assert!(commit(&mut context, &c, &cfg, &claim, result(&model.id), now).is_err());
            assert!(!redecision::pending_attempt(&db).unwrap());
            assert!(p.fills.is_empty());
            decision_id = committed["decision_id"].as_str().unwrap().to_owned();
            assert_eq!(
                redecision::active_plan(&db, &c).unwrap().unwrap()["decision_id"],
                decision_id
            );
            let quote = Quote {
                bid: Price::parse("100").unwrap(),
                ask: Price::parse("100.05").unwrap(),
                bid_units: 100,
                deeper_bids: Vec::new(),
                ask_units: 100,
                source: now,
                receipt: now,
            };
            let quotes = BTreeMap::from([(instrument.key.clone(), quote)]);
            for _ in 0..2 {
                wide::commit_quotes(&mut db, &c, &mut p, &quotes, now, "original", || now + age)
                    .unwrap();
            }
            let verdict: String = db
                .query_row(
                    "SELECT verdict FROM planner_action WHERE decision=? AND idx=0",
                    [&decision_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(verdict, expected);
            let receipt: i64 = db
                .query_row(
                    "SELECT receipt FROM ticks WHERE event='wide_quotes' ORDER BY id DESC LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(receipt, now);
        }
        assert_eq!(p.fills.len(), 1);
        assert_eq!(
            p.fills[0].decision_id.as_deref(),
            Some(decision_id.as_str())
        );
    }
}
