//! Owner projections. Keep the ledger, control records and report digests private.
use super::*;
use nivra_core::research::PromotionState;
use nivra_store::research_memory::Store;
use nivra_store::research_v3::ArenaStore;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{OnceLock, RwLock};

type FileStamp = Option<(u64, u64, u128)>;
type ProgressCacheKey = (PathBuf, FileStamp, FileStamp);
type ProgressCacheEntry = (ProgressCacheKey, Arc<CachedReply>);

static PROGRESS_CACHE: OnceLock<RwLock<Option<ProgressCacheEntry>>> = OnceLock::new();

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
    if matches!(route, Route::Progress) {
        let key = (
            path.clone(),
            file_stamp(&path.join("research.sqlite")),
            file_stamp(&path.join("research.sqlite-wal")),
        );
        let slot = PROGRESS_CACHE.get_or_init(|| RwLock::new(None));
        if let Ok(guard) = slot.read()
            && let Some((cached_key, cached)) = guard.as_ref()
            && *cached_key == key
        {
            return cached.respond(head);
        }
        if matches!(path.join("research.sqlite").try_exists(), Ok(false)) {
            let cached = Arc::new(CachedReply::from_value(
                json!({"v":1,"rows":[],"sessions":[],"nights":[],"trajectories":[],"forward_tests":[],"next":null}),
            ));
            if let Ok(mut guard) = slot.write() {
                *guard = Some((key, Arc::clone(&cached)));
            }
            return cached.respond(head);
        }
        let built = (|| {
            let store = Store::open_read_only(&path).map_err(|e| e.0)?;
            let arenas = ArenaStore::read_only(store.into_connection());
            let nights = arenas.dashboard_nights(14).map_err(|e| e.0)?;
            let trajectories = arenas.dashboard_trajectories().map_err(|e| e.0)?;
            let forward_tests = arenas.dashboard_forward_tests().map_err(|e| e.0)?;
            Ok::<_, &str>(json!({
                "v": 1,
                "nights": nights,
                "trajectories": trajectories,
                "forward_tests": forward_tests,
            }))
        })();
        return match built {
            Ok(body) => {
                let cached = Arc::new(CachedReply::from_value(body));
                if let Ok(mut guard) = slot.write() {
                    *guard = Some((key, Arc::clone(&cached)));
                }
                cached.respond(head)
            }
            Err(reason) => error("503 Service Unavailable", reason),
        };
    }
    if matches!(path.join("research.sqlite").try_exists(), Ok(false)) {
        return json_reply(
            head,
            json!({"v":1,"rows":[],"sessions":[],"nights":[],"trajectories":[],"forward_tests":[],"next":null}),
        );
    }
    let result = (|| {
        let store = Store::open_read_only(&path).map_err(|e| e.0)?;
        if matches!(route, Route::Decisions) {
            return Ok(json!({"v":1,"rows":store.decision_results().map_err(|e|e.0)?}));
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
        let mut keys = store.scoreboard_promotions().map_err(|e| e.0)?;
        keys.sort_by_key(|(p, _)| {
            (
                p.arena.sleeve().as_str(),
                p.arena.slot().map(|s| s.as_str()),
            )
        });
        let sessions = store.score_sessions(days).map_err(|e| e.0)?;
        let mut rows = vec![];
        let mut next = None;
        for (key, forward_sessions) in keys {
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
            let all = store
                .version_scores(&key.strategy_id, key.arena.sleeve(), slot_of)
                .map_err(|e| e.0)?;
            let first_session = all.first().map(|s| s.session);
            let scores=all.into_iter().rev().take(days as usize).filter(|s|query.is_none()||sessions.contains(&s.session)).map(|s|json!({
                "session":s.session,"net_pnl":s.net_pnl,"trades":s.trades,"drawdown_bps":s.drawdown_bps,"actions":s.actions,"refusals":s.refusals,"failures":s.failures,"regime_tags":s.regime_tags,"inconclusive":s.inconclusive,
                "breach":s.inconclusive.is_none() && policy.clean(&s).is_err()
            })).collect::<Vec<_>>();
            rows.push(json!({"version":key.strategy_id,"arena":key.arena,"sleeve":sleeve,"slot":slot_of,"rung":rung,"state":key.state,"stage":stage,"reason":key.reason,"clean_sessions":forward_sessions,"required_sessions":null,"at_ms":key.since_ms,"pinned":controls.pinned.get(sleeve)==Some(&key.strategy_id),"disabled":controls.disabled.contains(&key.strategy_id),"first_session":first_session,"scores":scores}));
        }
        Ok::<_, &str>(json!({"v":1,"rows":rows,"sessions":sessions,"next":next}))
    })();
    match result {
        Ok(body) => json_reply(head, body),
        Err(reason) => error("503 Service Unavailable", reason),
    }
}
