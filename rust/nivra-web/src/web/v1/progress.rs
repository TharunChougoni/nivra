//! Owner projections. Keep the ledger, control records and report digests private.
use super::*;
use nivra_store::research_memory::Store;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
struct Controls {
    pinned: BTreeMap<String, String>,
    disabled: BTreeSet<String>,
}

fn controls(root: &Path) -> std::result::Result<Controls, &'static str> {
    let path = root.join("strategy-library/controls.json");
    let mut state = Controls::default();
    let fail = "strategy_controls_invalid";
    if !path.try_exists().map_err(|_| fail)? {
        return Ok(state);
    }
    let log: Value =
        serde_json::from_slice(&crate::read_bounded(&path, 16 << 20).map_err(|_| fail)?)
            .map_err(|_| fail)?;
    for record in log["controls"].as_array().ok_or(fail)? {
        let c = &record["control"];
        let field = |key: &str| c[key].as_str().map(str::to_owned).ok_or(fail);
        let sleeve = c["sleeve"].as_str().unwrap_or("cash_intraday");
        match c["action"].as_str() {
            Some("pin") if sleeve != "options" => {
                state.pinned.insert(sleeve.into(), field("strategy_id")?);
            }
            Some("unpin") => {
                state.pinned.remove(sleeve);
            }
            Some("disable") => {
                state.disabled.insert(field("strategy_id")?);
            }
            Some("enable") => {
                state.disabled.remove(&field("strategy_id")?);
            }
            Some("rollback") => {
                state.disabled.insert(field("from")?);
                state.pinned.insert("cash_intraday".into(), field("to")?);
            }
            Some("lane_select" | "pin") => {}
            _ => return Err(fail),
        }
    }
    Ok(state)
}

pub(super) fn read(
    head: &str,
    route: Route,
    root: Option<&Path>,
    view: &Arc<Mutex<Value>>,
) -> Response {
    let Some(root) = root.and_then(Path::parent) else {
        return error("503 Service Unavailable", "session_unavailable");
    };
    let path = root.join("research");
    let query = if let Route::Scoreboard(q) = &route {
        Some(q)
    } else {
        None
    };
    let (mut offset, mut limit, mut days) = (0, usize::MAX, 1);
    if let Some(q) = query {
        let (Ok(cursor), Ok(size), Some(n)) = (
            page_offset(q, "cursor"),
            page_limit(q, "limit", 30, 100),
            match q.get("sessions") {
                None | Some("12") => Some(12),
                Some("20") => Some(20),
                _ => None,
            },
        ) else {
            return error("400 Bad Request", "scoreboard_page_invalid");
        };
        if !matches!(
            q.get("sleeve"),
            None | Some("options" | "cash_intraday" | "cash_swing")
        ) || !matches!(
            q.get("stage"),
            None | Some("running" | "eligible" | "candidate" | "retired" | "demoted")
        ) {
            return error("400 Bad Request", "scoreboard_filter_invalid");
        }
        (offset, limit, days) = (cursor, size, n);
    }
    if matches!(path.join("research.sqlite").try_exists(), Ok(false)) {
        return json_reply(
            head,
            json!({"v":1,"rows":[],"sessions":[],"nights":[],"jobs":{},"next":null}),
        );
    }
    let result = (|| {
        let store = Store::open_read_only(&path).map_err(|e| e.0)?;
        if matches!(route, Route::Decisions) {
            return Ok(json!({"v":1,"rows":store.decision_results().map_err(|e|e.0)?}));
        }
        if matches!(route, Route::Progress) {
            let nights=store.funnel_before(NaiveDate::from_ymd_opt(9999,12,31).ok_or("date_invalid")?,14).map_err(|e|e.0)?.into_iter().map(|n|json!({
                "night":n.night,"plan_state":n.plan_state,"goal_turns":n.goal_turns,"blocking_reason":n.blocking_reason,
                "backtests":{"bars":n.bar_backtests,"minute":n.minute_backtests,"quote_replay":n.quote_replay_backtests,"option":n.option_backtests,"total":n.backtests()},
                "passed_holdout":n.passed_holdout,"verdicts":n.verdicts,"registrations":n.registrations,"progressed":n.progressed()
            })).collect::<Vec<_>>();
            return Ok(json!({"v":1,"nights":nights,"jobs":store.job_counts().map_err(|e|e.0)?}));
        }
        let controls = controls(root)?;
        let (sleeves, slot, policy) = {
            let view = view.lock().map_err(|_| "view_unavailable")?;
            let policy = serde_json::from_value::<
                Option<nivra_core::qualification::QualificationPolicy>,
            >(view["qualification_policy"].clone())
            .map_err(|_| "qualification_policy_invalid")?
            .unwrap_or_default();
            (
                view["sleeves"].clone(),
                view["options_authority"]["authority"]["slot"].clone(),
                policy,
            )
        };
        let mut keys = store.qualifications().map_err(|e| e.0)?;
        keys.sort_by_key(|k| (k.sleeve.as_str(), k.slot.map(|s| s.as_str())));
        let sessions = store.score_sessions(days).map_err(|e| e.0)?;
        let mut rows = vec![];
        let mut next = None;
        for key in keys {
            let sleeve = key.sleeve.as_str();
            let q = &key.qualification;
            let running = key.slot.is_none_or(|k| slot == k.as_str())
                && sleeves.as_array().into_iter().flatten().any(|s| {
                    s["sleeve"] == sleeve
                        && s["entries"]["writers"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .any(|w| w["kind"] == "strategy_run" && w["id"] == key.version)
                });
            let stage = if running { "running" } else { q.rung.as_str() };
            if query.is_some_and(|f| {
                f.get("sleeve").is_some_and(|v| v != sleeve)
                    || f.get("stage").is_some_and(|v| v != stage)
            }) {
                continue;
            }
            if offset > 0 {
                offset -= 1;
                continue;
            }
            if rows.len() == limit {
                next = Some((page_offset(query.unwrap(), "cursor")? + limit).to_string());
                break;
            }
            let scores=store.recent_scores(&key,days).map_err(|e|e.0)?.into_iter().filter(|s|query.is_none()||sessions.contains(&s.session)).map(|s|json!({
                "session":s.session,"net_pnl":s.net_pnl,"trades":s.trades,"drawdown_bps":s.drawdown_bps,"actions":s.actions,"refusals":s.refusals,"failures":s.failures,"regime_tags":s.regime_tags,"inconclusive":s.inconclusive,
                "breach":(s.inconclusive.is_none() && policy.clean(&s).is_err()) || (q.session==Some(s.session) && matches!(q.reason.as_str(),"shadow_refusals_over_limit"|"demoted_drawdown"|"demoted_strategy_failures"))
            })).collect::<Vec<_>>();
            rows.push(json!({"version":key.version,"sleeve":sleeve,"slot":key.slot,"rung":q.rung.as_str(),"stage":stage,"reason":q.reason,"clean_sessions":q.clean_sessions,"required_sessions":q.required_sessions,"at_ms":key.at_ms,"pinned":controls.pinned.get(sleeve)==Some(&key.version),"disabled":controls.disabled.contains(&key.version),"scores":scores}));
        }
        Ok::<_, &str>(json!({"v":1,"rows":rows,"sessions":sessions,"next":next}))
    })();
    match result {
        Ok(body) => json_reply(head, body),
        Err(reason) => error("503 Service Unavailable", reason),
    }
}
