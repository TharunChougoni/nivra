//! Owner projections. Keep the ledger, control records and report digests private.
use super::*;
use nivra_core::research::PromotionState;
use nivra_store::research_memory::Store;
use nivra_store::research_v3::ArenaStore;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

use nivra_core::book::SleeveId;
use nivra_core::strategy_controls::{ControlLog, disabled, pinned};

/// The owner's pins and disables, folded the way the engine folds them.
struct Controls {
    pinned: BTreeMap<&'static str, String>,
    disabled: BTreeSet<String>,
}

fn controls(root: &Path) -> std::result::Result<Controls, &'static str> {
    let path = root.join("strategy-library/controls.json");
    let fail = "strategy_controls_invalid";
    let log: ControlLog = if path.try_exists().map_err(|_| fail)? {
        serde_json::from_slice(&crate::read_bounded(&path, 16 << 20).map_err(|_| fail)?)
            .map_err(|_| fail)?
    } else {
        ControlLog::default()
    };
    // Options versions are never pinned, only disabled.
    let pinned = [SleeveId::CashIntraday, SleeveId::CashSwing]
        .into_iter()
        .filter_map(|sleeve| Some((sleeve.as_str(), pinned(&log.controls, sleeve)?)))
        .collect();
    Ok(Controls {
        pinned,
        disabled: disabled(&log.controls),
    })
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
            let arenas = ArenaStore::read_only(
                Store::open_read_only(&path)
                    .map_err(|e| e.0)?
                    .into_connection(),
            );
            let mut nights = vec![];
            for night in arenas.recent_nights(14).map_err(|e| e.0)? {
                let Some(day) = arenas.day(night).map_err(|e| e.0)? else {
                    continue;
                };
                let explore: i64 = day.counters["explore"]
                    .as_object()
                    .map_or(0, |m| m.values().filter_map(Value::as_i64).sum());
                nights.push(json!({
                    "night":night,"kind":day.night.kind,"plan_state":day.plan_state,"replans":day.replans,
                    "goal_turns":day.counters["goal_turns"].as_i64().unwrap_or(0),
                    "blocking_reason":day.stop_reason,"blocked_arenas":day.counters["blocked"],
                    "quotas":day.quotas,"explore":day.counters["explore"],
                    "backtests":{"total":explore},"progressed":explore > 0
                }));
            }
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
        let arenas = ArenaStore::read_only(
            Store::open_read_only(&path)
                .map_err(|e| e.0)?
                .into_connection(),
        );
        let mut keys = arenas.promotions().map_err(|e| e.0)?;
        keys.sort_by_key(|p| {
            (
                p.arena.sleeve().as_str(),
                p.arena.slot().map(|s| s.as_str()),
            )
        });
        let sessions = store.score_sessions(days).map_err(|e| e.0)?;
        let mut rows = vec![];
        let mut next = None;
        for key in keys {
            let sleeve = key.arena.sleeve().as_str();
            let slot_of = key.arena.slot();
            let running = slot_of.is_none_or(|k| slot == k.as_str())
                && sleeves.as_array().into_iter().flatten().any(|s| {
                    s["sleeve"] == sleeve
                        && s["entries"]["writers"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .any(|w| w["kind"] == "strategy_run" && w["id"] == key.strategy_id)
                });
            let rung = match key.state {
                PromotionState::Forward => "candidate",
                PromotionState::Eligible | PromotionState::Probation => "eligible",
                PromotionState::Demoted => "demoted",
                PromotionState::Retired => "retired",
            };
            let stage = if running { "running" } else { rung };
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
            let forward = arenas
                .forward_rows_for_candidate(key.candidate_id)
                .map_err(|e| e.0)?;
            let all = store
                .version_scores(&key.strategy_id, key.arena.sleeve(), slot_of)
                .map_err(|e| e.0)?;
            let first_session = all.first().map(|s| s.session);
            let scores=all.into_iter().rev().take(days as usize).filter(|s|query.is_none()||sessions.contains(&s.session)).map(|s|json!({
                "session":s.session,"net_pnl":s.net_pnl,"trades":s.trades,"drawdown_bps":s.drawdown_bps,"actions":s.actions,"refusals":s.refusals,"failures":s.failures,"regime_tags":s.regime_tags,"inconclusive":s.inconclusive,
                "breach":s.inconclusive.is_none() && policy.clean(&s).is_err()
            })).collect::<Vec<_>>();
            rows.push(json!({"version":key.strategy_id,"arena":key.arena,"sleeve":sleeve,"slot":slot_of,"rung":rung,"state":key.state,"stage":stage,"reason":key.reason,"clean_sessions":forward.len(),"required_sessions":null,"at_ms":key.since_ms,"pinned":controls.pinned.get(sleeve)==Some(&key.strategy_id),"disabled":controls.disabled.contains(&key.strategy_id),"first_session":first_session,"scores":scores}));
        }
        Ok::<_, &str>(json!({"v":1,"rows":rows,"sessions":sessions,"next":next}))
    })();
    match result {
        Ok(body) => json_reply(head, body),
        Err(reason) => error("503 Service Unavailable", reason),
    }
}
