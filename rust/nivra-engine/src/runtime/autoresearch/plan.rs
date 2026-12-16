//! The night plan: one deterministic status card per arena for the planner,
//! its structured JSON answer parsed into `arena_idea` rows within tonight's
//! quotas, and the rule that asks for a re-plan.
use super::arena::{evidence_of, index, quota_left};
use super::settings::AutoresearchSettings;
use crate::runtime::Result;
use chrono::NaiveDate;
use nivra_core::research::*;
use nivra_store::research_memory::{FindingQuery, Store};
use nivra_store::research_v3::{ArenaIdea, ArenaStore, IdeaStatus, ResearchDay};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Ideas the goal turns still work through.
pub(crate) const LIVE: [IdeaStatus; 3] =
    [IdeaStatus::Open, IdeaStatus::Testing, IdeaStatus::Promising];
/// A re-plan needs this much of the night left.
pub(crate) const REPLAN_MARGIN_MS: i64 = 90 * 60_000;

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
/// ledger, the versions in forward test and their forward-vs-backtest
/// ratio, recent demotions, families, negative findings and tonight's quota.
pub(crate) fn card(
    settings: &AutoresearchSettings,
    store: &Store,
    arenas: &ArenaStore,
    night: NaiveDate,
    arena: ArenaId,
    blocked: Option<&str>,
) -> Result<Value> {
    let s = settings.arena(arena);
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
        let expected = p.expected_daily_net.to_f64();
        let view = json!({"strategy_id":p.strategy_id,"candidate_id":p.candidate_id,"state":p.state,
            "reason":p.reason,"forward_sessions":rows.len(),"forward_mean":mean,
            "expected_daily_net":expected,
            "forward_vs_backtest":(expected.abs() > 0.).then(|| mean / expected)});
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
            limit: 5,
            ..FindingQuery::default()
        })?
        .into_iter()
        .filter(|f| f.kind == "negative")
        .map(|f| json!({"family":f.family,"candidate_id":f.candidate_id,"claim":f.claim}))
        .collect();
    let ideas = arenas.ideas(Some(arena), &LIVE)?.len();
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
        "negative_findings":negatives,
        "open_ideas":ideas,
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

/// One idea in the planner's answer.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PlannedIdea {
    pub arena: ArenaId,
    pub idea_path: String,
    #[serde(rename = "move")]
    pub move_kind: ResearchMove,
    #[serde(default)]
    pub parent_candidate: Option<i64>,
    #[serde(default)]
    pub family_hint: Option<String>,
    pub hypothesis: String,
    pub falsifier: String,
    #[serde(default)]
    pub grid: Option<Value>,
    #[serde(default)]
    pub max_variants: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanAnswer {
    ideas: Vec<PlannedIdea>,
    #[serde(default)]
    #[allow(dead_code)]
    notes: Option<String>,
}

/// The JSON object in a model's answer, fenced or bare.
fn json_object(text: &str) -> Option<&str> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    (start < end).then(|| &text[start..=end])
}

fn text_ok(text: &str, max: usize) -> bool {
    !text.trim().is_empty() && text.chars().count() <= max
}

/// Parse and admit the planner's answer: every idea must name an enabled
/// arena with quota left tonight, a workspace idea file under
/// `ideas/<night>/`, a falsifiable hypothesis, and a parent from its own
/// arena. Ideas past an arena's quota are dropped. Returns the rows written
/// and why any were refused.
pub(crate) fn admit(
    settings: &AutoresearchSettings,
    arenas: &ArenaStore,
    day: &ResearchDay,
    text: &str,
    now: i64,
) -> Result<(Vec<i64>, Vec<Value>)> {
    let answer: PlanAnswer = json_object(text)
        .and_then(|json| serde_json::from_str(json).ok())
        .ok_or("plan_json_invalid")?;
    let night = day.night.night_id;
    let prefix = format!("ideas/{night}/");
    let mut per_arena: BTreeMap<ArenaId, u32> = BTreeMap::new();
    let mut written = Vec::new();
    let mut refused = Vec::new();
    for idea in answer.ideas.into_iter().take(40) {
        let spent = day.counters["explore"][idea.arena.as_str()]
            .as_u64()
            .unwrap_or(0) as u32;
        let quota = day.quotas[index(idea.arena)].explore.saturating_sub(spent);
        let taken = per_arena.entry(idea.arena).or_default();
        let reason = if !settings.arena(idea.arena).enabled {
            Some("arena_disabled")
        } else if quota == 0 || *taken >= quota {
            Some("arena_quota_spent")
        } else if !idea.idea_path.starts_with(&prefix)
            || !idea.idea_path.ends_with(".md")
            || idea.idea_path.contains("..")
            || idea.idea_path.len() > 256
        {
            Some("idea_path_invalid")
        } else if !text_ok(&idea.hypothesis, 1000) || !text_ok(&idea.falsifier, 500) {
            Some("idea_text_invalid")
        } else if idea
            .family_hint
            .as_deref()
            .is_some_and(|f| !nivra_core::autoresearch::slug_ok(f, 32))
        {
            Some("family_hint_invalid")
        } else if let Some(parent) = idea.parent_candidate
            && arenas
                .candidate(parent)?
                .is_none_or(|c| c.arena != idea.arena)
        {
            Some("parent_unavailable")
        } else {
            None
        };
        if let Some(reason) = reason {
            refused.push(json!({"arena":idea.arena,"idea_path":idea.idea_path,"reason":reason}));
            continue;
        }
        let variants = idea.max_variants.unwrap_or(1).max(1).min(quota - *taken);
        *taken += variants;
        written.push(arenas.create_idea(&ArenaIdea {
            night_id: Some(night),
            arena: idea.arena,
            path: Some(idea.idea_path),
            family_hint: idea.family_hint,
            move_kind: idea.move_kind,
            hypothesis: idea.hypothesis,
            falsifier: idea.falsifier,
            parent_candidate: idea.parent_candidate,
            grid: idea.grid,
            max_variants: idea.max_variants.map(|_| variants),
            status: IdeaStatus::Open,
            note: None,
            created_ms: now,
            updated_ms: now,
        })?);
    }
    Ok((written, refused))
}

/// The live ideas the goal turns work through, in arenas that still have
/// quota tonight.
pub(crate) fn queue(arenas: &ArenaStore, night: NaiveDate) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for (id, idea) in arenas.ideas(None, &LIVE)? {
        if quota_left(arenas, night, idea.arena)?.is_some_and(|left| left == 0) {
            continue;
        }
        out.push(
            json!({"idea_id":id,"arena":idea.arena,"path":idea.path,"move":idea.move_kind,
            "family_hint":idea.family_hint,"parent_candidate":idea.parent_candidate,
            "hypothesis":idea.hypothesis,"falsifier":idea.falsifier,"grid":idea.grid,
            "max_variants":idea.max_variants,"status":idea.status,"night":idea.night_id}),
        );
    }
    Ok(out)
}

/// Closed families on active partitions: a family whose scored variants
/// tripped the PBO overfitting cap, labeled `<arena>:<family_hint>` or
/// `<arena>:family#<id>` when no hint exists.
pub(crate) fn closed_families(arenas: &ArenaStore) -> Result<Vec<String>> {
    let mut closed = BTreeSet::new();
    for arena in ArenaId::ALL {
        let Some(partition) = arenas.active_partition(arena)? else {
            continue;
        };
        for evaluation in arenas.scored(partition.id, Tier::Explore)? {
            if evaluation.reason.as_deref() != Some("family_closed_pbo") {
                continue;
            }
            let Some(candidate) = arenas.candidate(evaluation.candidate_id)? else {
                continue;
            };
            let family = candidate.family;
            if let Some(label) = candidate
                .family_hint
                .or_else(|| family.map(|family| format!("family#{family}")))
            {
                closed.insert(format!("{}:{label}", arena.as_str()));
            }
        }
    }
    Ok(closed.into_iter().collect())
}

/// Whether the night should ask the planner again: the queue is empty, an
/// idle stall hit, or (once a goal turn ran) an arena still has quota with no
/// live direction; at least 90 minutes, quota, turns and re-plans remain.
pub(crate) fn replan_due(
    settings: &AutoresearchSettings,
    arenas: &ArenaStore,
    day: &ResearchDay,
    turns_left: u32,
    now: i64,
    idle_stalled: bool,
) -> Result<bool> {
    let night = day.night.night_id;
    let queue = queue(arenas, night)?;
    let mut quota = 0u32;
    let mut starved = false;
    for arena in ArenaId::ALL {
        let left = quota_left(arenas, night, arena)?.unwrap_or(0);
        quota += left;
        if left > 0 && !queue.iter().any(|idea| idea["arena"] == arena.as_str()) {
            starved = true;
        }
    }
    let started = day.counters["goal_turns"].as_i64().unwrap_or(0) > 0;
    Ok((queue.is_empty() || idle_stalled || (started && starved))
        && day.night.close_ms - now > REPLAN_MARGIN_MS
        && quota > 0
        && turns_left > 0
        && day.replans < settings.replans_per_day)
}

/// The best explore evidence of an arena's live forward versions, for the
/// planner's mutate-parent moves. Kept small: the curve, not the trades.
pub(crate) fn parents(arenas: &ArenaStore, arena: ArenaId) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for p in arenas.promotions()? {
        if p.arena != arena || matches!(p.state, PromotionState::Demoted | PromotionState::Retired)
        {
            continue;
        }
        if let Some(e) = arenas.latest_scored(p.candidate_id, Tier::Explore)? {
            let evidence = evidence_of(e.evidence_blob.as_deref())?;
            out.push(
                json!({"candidate_id":p.candidate_id,"strategy_id":p.strategy_id,
                "explore_sharpe":evidence.sharpe(),"explore_days":evidence.daily.len()}),
            );
        }
    }
    Ok(out)
}
