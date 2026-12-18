//! Read-only status projection for the dashboard and CLI.
use crate::runtime::autoresearch::{
    AutoresearchSettings, cli, close_delay_wait, enabled, promotion, research_root,
};
use crate::runtime::file_stamp::{Cached, FileStamp};
use crate::runtime::planner::PlannerConfig;
use crate::runtime::{Config, Result};
use chrono::NaiveDate;
use nivra_core::research::{ArenaId, PromotionState};
use nivra_core::time::ist_date;
use serde_json::{Value, json};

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
            let db = FileStamp::sqlite(&research_root(c).ok()?.join("research.sqlite"))?;
            let calendar = cli::calendar(c, now);
            let opens_at = close_delay_wait(c, cfg, calendar.0, now).ok()?;
            Some((db, ist_date(now), calendar, opens_at, settings.clone()))
        })();
        self.0.get(key, || status(c, cfg, now))
    }
}

/// The loop's state for the dashboard: the last step, today's budget left,
/// tonight's quotas and plan, and each arena's partition, trials and
/// forward tests. Read only.
pub(crate) fn status(c: &Config, cfg: &PlannerConfig, now: i64) -> Value {
    let Some(settings) = enabled(cfg) else {
        return json!({"enabled":false});
    };
    let read = || -> Result<Value> {
        let store = nivra_store::research_memory::Store::open_read_only(&research_root(c)?)?;
        let state = store.loop_state()?;
        let limits = settings.day_limits();
        let report = state
            .as_ref()
            .map(|s| s["report"].clone())
            .unwrap_or(Value::Null);
        let (trading_today, _, _) = cli::calendar(c, now);
        let opens_at = close_delay_wait(c, cfg, trading_today, now)?;
        let next_work = match opens_at {
            Some(opens_at) => Value::from(opens_at),
            None => report["next_step_ms"].clone(),
        };
        let reported_night = report["night"]
            .as_str()
            .and_then(|d| d.parse::<NaiveDate>().ok());
        let budget_night = reported_night
            .unwrap_or_else(|| ist_date(now - i64::from(settings.stop_minute) * 60_000));
        let spent = store.day_spend(budget_night)?;
        let arenas = nivra_store::research_v3::ArenaStore::read_only(store.into_connection());
        let night = reported_night.or(arenas.recent_nights(1)?.first().copied());
        let day = night.map(|n| arenas.day(n)).transpose()?.flatten();
        let promotions = arenas.promotions()?;
        let mut rows = Vec::new();
        for arena in ArenaId::ALL {
            let s = settings.arena(arena);
            let partition = arenas.active_partition(arena)?;
            let (n, prior) = arenas.arena_ledger(arena)?;
            let count = |state| {
                promotions
                    .iter()
                    .filter(|p| p.arena == arena && p.state == state)
                    .count()
            };
            rows.push(json!({
                "arena":arena,"enabled":s.enabled,
                "partition":partition.as_ref().map(|p| json!({"version":p.version,
                    "looks_used":p.looks_used,"look_budget":p.look_budget,
                    "explore":p.spec.explore})),
                "trials":{"n":n,"prior_effective":prior},
                "forward":count(PromotionState::Forward),
                "eligible":count(PromotionState::Eligible),
                "probation":count(PromotionState::Probation),
                "demoted":count(PromotionState::Demoted),
                "retired":count(PromotionState::Retired),
                "forward_capacity":s.forward_capacity,
                "min_forward_sessions":settings.forward_policy(arena, None).min_sessions,
                "quota":day.as_ref().map(|d| d.quotas[super::super::arena::index(arena)].explore),
                "explore_spent":day.as_ref().map(|d| d.counters["explore"][arena.as_str()].clone()),
                "blocked":day.as_ref().map(|d| d.counters["blocked"][arena.as_str()].clone()),
            }));
        }
        Ok(json!({
            "enabled":true,
            "state":report["state"],"reason":report["reason"],
            "reason_detail":report["reason_detail"],
            "stall":state.as_ref().map(|s| s["stall"].clone()),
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
            "night":day.as_ref().map(|d| json!({"night":d.night.night_id,"kind":d.night.kind,
                "plan_state":d.plan_state,"replans":d.replans,"counters":d.counters})),
            "arenas":rows,
            "forward_tests":promotion::status(&arenas, None)?["forward_tests"],
            "plan_model":settings.plan.as_ref().map(|plan| &plan.model),
        }))
    };
    read().unwrap_or_else(|error| {
        json!({"enabled":true,"state":"unavailable",
            "reason":crate::runtime::harness::failure_reason(error.as_ref())})
    })
}
