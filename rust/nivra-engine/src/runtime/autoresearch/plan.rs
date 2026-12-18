//! Evidence for the nightly adviser and the researcher. Only Explore scores are visible.
use super::arena::quota_left;
use super::runner::ArenaRunner;
use crate::runtime::Result;
use chrono::NaiveDate;
use nivra_core::research::*;
use nivra_store::research_memory::{FindingQuery, Store};
use nivra_store::research_v3::ArenaStore;
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(crate) fn recent_explore(arenas: &ArenaStore, runner: &dyn ArenaRunner) -> Result<Vec<Value>> {
    let mut recent = Vec::new();
    for arena in ArenaId::ALL {
        if let Some(partition) = arenas.active_partition(arena)? {
            recent.extend(arenas.recent_explore(partition.id, &runner.engine_sha256(arena))?);
        }
    }
    Ok(recent)
}

/// One family on the active partition: its variants, how many passed
/// Explore, and whether the overfitting check closed it.
fn families(arenas: &ArenaStore, partition: i64) -> Result<Vec<Value>> {
    let mut by: BTreeMap<i64, (u32, u32, bool)> = BTreeMap::new();
    for e in arenas.scored(partition, Tier::Explore)? {
        let family = arenas
            .candidate(e.candidate_id)?
            .and_then(|c| c.family)
            .unwrap_or(-e.candidate_id);
        let entry = by.entry(family).or_default();
        entry.0 += 1;
        entry.1 += u32::from(e.verdict.as_deref() == Some("pass"));
        entry.2 |= e.reason.as_deref() == Some("family_closed_pbo");
    }
    Ok(by
        .into_iter()
        .map(|(family, (variants, passes, closed))| {
            json!({"family":family,"variants":variants,"explore_passes":passes,
                "pass_rate":f64::from(passes)/f64::from(variants.max(1)),"closed":closed})
        })
        .collect())
}

/// The planner's card for one arena: its partition and looks, the trial
/// ledger, the versions in forward test and their forward results, recent demotions, families, negative findings and tonight's quota.
pub(crate) fn card(
    x: &super::arena::Ctx<'_>,
    store: &Store,
    arenas: &ArenaStore,
    night: NaiveDate,
    arena: ArenaId,
    blocked: Option<&str>,
) -> Result<Value> {
    let s = x.settings.arena(arena);
    if !s.enabled {
        return Ok(json!({"arena":arena,"enabled":false}));
    }
    let (lifetime, prior) = arenas.arena_ledger(arena)?;
    let partition = arenas.active_partition(arena)?;
    let fams = match &partition {
        Some(p) => families(arenas, p.id)?,
        None => Vec::new(),
    };
    let promotions: Vec<_> = arenas
        .promotions()?
        .into_iter()
        .filter(|p| p.arena == arena)
        .collect();
    let mut live = Vec::new();
    let mut demoted = Vec::new();
    for p in &promotions {
        let rows = arenas.forward_rows_for_candidate(p.candidate_id)?;
        let mean = if rows.is_empty() {
            0.
        } else {
            rows.iter().map(|r| r.net_pnl.to_f64()).sum::<f64>() / rows.len() as f64
        };
        let view = json!({"strategy_id":p.strategy_id,"candidate_id":p.candidate_id,"state":p.state,
            "reason":p.reason,"forward_sessions":rows.len(),"forward_mean":mean,
        });
        match p.state {
            PromotionState::Demoted | PromotionState::Retired => demoted.push(view),
            _ => live.push(view),
        }
    }
    demoted.reverse();
    demoted.truncate(5);
    let negatives: Vec<Value> = store
        .findings(&FindingQuery {
            arena: Some(arena.as_str()),
            kind: Some("negative"),
            limit: 5,
            ..FindingQuery::default()
        })?
        .into_iter()
        .map(|f| json!({"family":f.family,"candidate_id":f.candidate_id,"claim":f.claim}))
        .collect();
    let eligible = promotions.iter().any(|p| {
        matches!(
            p.state,
            PromotionState::Eligible | PromotionState::Probation
        )
    });
    let grades = desk_grade(store, night)?;
    Ok(json!({
        "arena":arena,"enabled":true,"blocked":blocked,
        "abi":arena.abi(),"engine":arena.engine(),
        "baseline":if eligible { "eligible_version" } else { "fallback" },
        "partition":partition.as_ref().map(|p| json!({"id":p.id,"version":p.version,
            "explore":p.spec.explore,"looks_used":p.looks_used,"look_budget":p.look_budget,
            "looks_left":p.look_budget.saturating_sub(p.looks_used)})),
        "trials":{"n":lifetime,"n_eff":prior + fams.len() as f64},
        "forward":live,
        "recent_demotions":demoted,
        "desk_grade":grades,
        "families":fams,
        "recent_explore":partition.as_ref().map(|p|arenas.recent_explore(p.id,&x.runner.engine_sha256(arena))).transpose()?,
        "negative_findings":negatives,
        "quota_tonight":quota_left(arenas, night, arena)?,
    }))
}

/// How the desk's recent switches graded against the versions they replaced,
/// desk-wide over the last ten graded sessions.
fn desk_grade(store: &Store, night: NaiveDate) -> Result<Value> {
    let mut verdicts: BTreeMap<String, u32> = BTreeMap::new();
    for grade in store.comparable_grades(night, 10)? {
        *verdicts.entry(grade.verdict).or_default() += 1;
    }
    Ok(json!(verdicts))
}
