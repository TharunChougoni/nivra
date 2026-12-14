//! Read-only dashboard projections over the 5-arena research store.
//!
//! Never exposes `evidence_blob`, validation numeric metrics, raw event bodies,
//! strategy source code, absolute filesystem paths, or raw planner text.
use super::*;
use chrono::NaiveDate;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const MAX_TRAJECTORY_POINTS: usize = 100;
const MAX_ARENA_CANDIDATES: usize = 30;
const MAX_ARENA_IDEAS: usize = 16;

#[derive(Clone, Debug, Serialize)]
pub struct DashboardValidateRange {
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub historical_challenge: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct DashboardPartition {
    pub id: i64,
    pub version: i64,
    pub opened_ms: i64,
    pub explore: DateRange,
    pub validate: Vec<DashboardValidateRange>,
    pub looks_used: u32,
    pub look_budget: u32,
    pub looks_reserved: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct DashboardBest {
    pub candidate_id: i64,
    pub sharpe: f64,
    pub net_pnl: Option<String>,
    pub max_drawdown_bps: Option<i64>,
    pub trades: Option<u64>,
    pub updated_ms: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct DashboardTrajectoryPoint {
    pub evaluation_id: i64,
    pub candidate_id: i64,
    pub updated_ms: i64,
    pub sharpe: Option<f64>,
    pub passed: bool,
    pub best_passing_sharpe: Option<f64>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct DashboardExplore {
    pub scored: u32,
    pub passed: u32,
    pub rejected: u32,
    pub invalid: u32,
    pub failed: u32,
    pub pending: u32,
    pub best: Option<DashboardBest>,
    pub best_passing: Option<DashboardBest>,
    pub trajectory: Vec<DashboardTrajectoryPoint>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DashboardExploreScore {
    pub sharpe: Option<f64>,
    pub net_pnl: Option<String>,
    pub max_drawdown_bps: Option<i64>,
    pub trades: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DashboardCandidateExplore {
    pub state: String,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub verdict: Option<String>,
    pub reason: Option<String>,
    pub score: Option<DashboardExploreScore>,
}

/// One-bit validation status only: never includes numeric validation metrics
/// or `evidence_blob`.
#[derive(Clone, Debug, Serialize)]
pub struct DashboardCandidateValidate {
    pub state: String,
    pub passed: Option<bool>,
    pub reason: Option<String>,
    pub at_ms: Option<i64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DashboardCandidate {
    pub id: i64,
    pub parent_id: Option<i64>,
    pub idea_id: Option<i64>,
    pub family: Option<i64>,
    pub family_hint: Option<String>,
    pub source_path: String,
    pub frozen_ms: i64,
    pub explore: Option<DashboardCandidateExplore>,
    pub validate: Option<DashboardCandidateValidate>,
    pub promotion: Option<PromotionState>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DashboardFamily {
    pub family: i64,
    pub scored: u32,
    pub passed: u32,
    pub looks_used: u32,
    pub best_candidate_id: Option<i64>,
    pub best_sharpe: Option<f64>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct DashboardPromotionCounts {
    pub forward: u32,
    pub eligible: u32,
    pub probation: u32,
    pub demoted: u32,
    pub retired: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct DashboardIdea {
    pub id: i64,
    pub arena: ArenaId,
    #[serde(rename = "move")]
    pub move_kind: ResearchMove,
    pub path: Option<String>,
    pub family_hint: Option<String>,
    pub hypothesis: String,
    pub falsifier: String,
    pub parent_candidate: Option<i64>,
    pub max_variants: Option<u32>,
    pub status: IdeaStatus,
    pub note: Option<String>,
    pub night: Option<NaiveDate>,
    pub created_ms: i64,
    pub updated_ms: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct DashboardPlanRefusal {
    pub arena: String,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct DashboardNightPlan {
    pub night: NaiveDate,
    pub kind: NightKind,
    pub plan_state: Option<String>,
    pub replans: u32,
    pub idea_ids: Vec<i64>,
    pub refused: Vec<DashboardPlanRefusal>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DashboardArena {
    pub arena: ArenaId,
    pub partition: Option<DashboardPartition>,
    pub lifetime_trials: u32,
    pub prior_effective: f64,
    pub explore: DashboardExplore,
    pub candidates: Vec<DashboardCandidate>,
    pub families: Vec<DashboardFamily>,
    pub promotion_counts: DashboardPromotionCounts,
    pub ideas: Vec<DashboardIdea>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DashboardNightArena {
    pub arena: ArenaId,
    pub quota: u32,
    pub explore_spent: i64,
    pub explore_scored: u32,
    pub explore_passed: u32,
    pub validation_queued: u32,
    pub validation_looked: u32,
    pub promoted_forward: u32,
    pub blocked: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DashboardNight {
    pub night: NaiveDate,
    pub kind: NightKind,
    pub plan_state: Option<String>,
    pub replans: u32,
    pub goal_turns: i64,
    pub blocking_reason: Option<String>,
    pub blocked_arenas: Value,
    pub quotas: [ArenaQuota; 5],
    pub explore: Value,
    pub backtests: DashboardNightBacktests,
    pub progressed: bool,
    pub plan: DashboardNightPlan,
    pub arenas: Vec<DashboardNightArena>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DashboardNightBacktests {
    pub total: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct DashboardPartitionTrajectory {
    pub partition_id: i64,
    pub partition_version: i64,
    pub opened_ms: i64,
    pub retired_ms: Option<i64>,
    pub looks_used: u32,
    pub look_budget: u32,
    pub scored: u32,
    pub passed: u32,
    pub points: Vec<DashboardTrajectoryPoint>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DashboardArenaTrajectory {
    pub arena: ArenaId,
    pub partitions: Vec<DashboardPartitionTrajectory>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DashboardForwardTest {
    pub candidate_id: i64,
    pub arena: ArenaId,
    pub strategy_id: String,
    pub state: PromotionState,
    pub reason: String,
    pub since_ms: i64,
    pub sessions: usize,
    pub trades: u64,
    pub forward_net: f64,
    pub forward_mean: f64,
    pub expected_daily_net: Amount,
    pub expected_sd: Amount,
    pub worst_drawdown_bps: Option<i64>,
    pub statistically_confirmed: bool,
}

struct RawExploreEval {
    id: i64,
    candidate_id: i64,
    state: String,
    net_pnl: Option<String>,
    sharpe: Option<f64>,
    max_drawdown_bps: Option<i64>,
    trades: Option<u64>,
    verdict: Option<String>,
    reason: Option<String>,
    created_ms: i64,
    updated_ms: i64,
}

#[derive(Default)]
struct FamilyAcc {
    scored: u32,
    passed: u32,
    best: Option<(bool, f64, i64)>,
}

#[derive(Clone, Copy, Default)]
struct NightEventCounts {
    explore_scored: u32,
    explore_passed: u32,
    validation_queued: u32,
    validation_looked: u32,
    promoted_forward: u32,
}

struct RawValidateEval {
    candidate_id: i64,
    state: String,
    reason: Option<String>,
    updated_ms: i64,
}

fn finite(v: Option<f64>) -> Option<f64> {
    v.filter(|x| x.is_finite())
}

fn parse_pnl(s: Option<&str>) -> Option<f64> {
    s.and_then(|raw| raw.parse::<f64>().ok())
        .filter(|x| x.is_finite())
}

/// Return a relative workspace path or basename only; never an absolute path or
/// parent traversal.
fn sanitize_relative_path(raw: &str) -> String {
    let trimmed = raw.trim().replace('\\', "/");
    if trimmed.is_empty() {
        return String::new();
    }
    let candidate = if let Some((_, tail)) = trimmed.rsplit_once("/workspace/") {
        tail
    } else if trimmed.starts_with('/') {
        trimmed.rsplit('/').next().unwrap_or("")
    } else {
        trimmed.as_str()
    };
    let clean: Vec<&str> = candidate
        .split('/')
        .filter(|seg| !seg.is_empty() && *seg != "." && *seg != ".." && !seg.starts_with('.'))
        .collect();
    if clean.is_empty() {
        trimmed
            .rsplit('/')
            .find(|seg| !seg.is_empty() && *seg != "." && *seg != "..")
            .unwrap_or("")
            .to_owned()
    } else {
        clean.join("/")
    }
}

fn parse_plan(day: &ResearchDay) -> DashboardNightPlan {
    let parsed: Option<Value> = day
        .plan_blob
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok());
    let idea_ids = parsed
        .as_ref()
        .and_then(|v| v["ideas"].as_array())
        .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    let refused = parsed
        .as_ref()
        .and_then(|v| v["refused"].as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let arena = item["arena"].as_str()?.trim();
                    let reason = item["reason"].as_str()?.trim();
                    if arena.is_empty() || reason.is_empty() {
                        return None;
                    }
                    Some(DashboardPlanRefusal {
                        arena: arena.to_owned(),
                        reason: reason.to_owned(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    DashboardNightPlan {
        night: day.night.night_id,
        kind: day.night.kind,
        plan_state: day.plan_state.clone(),
        replans: day.replans,
        idea_ids,
        refused,
    }
}

fn build_trajectory(scored: &[&RawExploreEval]) -> Vec<DashboardTrajectoryPoint> {
    let mut ordered: Vec<&RawExploreEval> = scored.to_vec();
    ordered.sort_by_key(|e| (e.updated_ms, e.id));
    let mut running_best: Option<f64> = None;
    let mut improvement_indices: Vec<usize> = Vec::new();
    let mut full: Vec<DashboardTrajectoryPoint> = Vec::with_capacity(ordered.len());
    for (idx, eval) in ordered.iter().enumerate() {
        let sharpe = finite(eval.sharpe);
        let passed = eval.verdict.as_deref() == Some("pass");
        if passed
            && let Some(s) = sharpe
            && running_best.is_none_or(|b| s > b)
        {
            running_best = Some(s);
            improvement_indices.push(idx);
        }
        full.push(DashboardTrajectoryPoint {
            evaluation_id: eval.id,
            candidate_id: eval.candidate_id,
            updated_ms: eval.updated_ms,
            sharpe,
            passed,
            best_passing_sharpe: running_best,
        });
    }
    downsample_trajectory(full, &improvement_indices, MAX_TRAJECTORY_POINTS)
}

fn downsample_trajectory(
    points: Vec<DashboardTrajectoryPoint>,
    improvements: &[usize],
    limit: usize,
) -> Vec<DashboardTrajectoryPoint> {
    let n = points.len();
    if n <= limit || limit < 2 {
        return points;
    }
    let mut keep = BTreeSet::new();
    keep.insert(0);
    keep.insert(n - 1);
    if improvements.len() + 2 <= limit {
        for &idx in improvements {
            keep.insert(idx);
        }
        let remaining = limit - keep.len();
        if remaining > 0 {
            let candidates: Vec<usize> = (0..n).filter(|idx| !keep.contains(idx)).collect();
            if candidates.len() <= remaining {
                keep.extend(candidates);
            } else {
                for slot in 0..remaining {
                    let pos = ((slot as f64 + 0.5) * candidates.len() as f64 / remaining as f64)
                        .floor() as usize;
                    keep.insert(candidates[pos.min(candidates.len() - 1)]);
                }
            }
        }
    } else {
        // Strictly bound to `limit` while keeping first, last, and evenly
        // spaced improvement points.
        let inner: Vec<usize> = improvements
            .iter()
            .copied()
            .filter(|&idx| idx > 0 && idx + 1 < n)
            .collect();
        let slots = limit - 2;
        for slot in 0..slots {
            let pos = (slot * inner.len()) / slots;
            keep.insert(inner[pos.min(inner.len() - 1)]);
        }
    }
    keep.into_iter().map(|idx| points[idx].clone()).collect()
}

fn arena_index(arena: ArenaId) -> usize {
    ArenaId::ALL
        .iter()
        .position(|a| *a == arena)
        .unwrap_or_default()
}

fn idea_status_rank(status: IdeaStatus) -> u8 {
    match status {
        IdeaStatus::Testing => 0,
        IdeaStatus::Open => 1,
        IdeaStatus::Promising => 2,
        IdeaStatus::Blocked => 3,
        IdeaStatus::Exhausted => 4,
    }
}

fn compare_best(a: &RawExploreEval, b: &RawExploreEval) -> std::cmp::Ordering {
    let sa = finite(a.sharpe);
    let sb = finite(b.sharpe);
    match (sa, sb) {
        (Some(x), Some(y)) => x
            .total_cmp(&y)
            .then_with(|| {
                parse_pnl(a.net_pnl.as_deref())
                    .unwrap_or(f64::NEG_INFINITY)
                    .total_cmp(&parse_pnl(b.net_pnl.as_deref()).unwrap_or(f64::NEG_INFINITY))
            })
            .then_with(|| a.candidate_id.cmp(&b.candidate_id)),
        (Some(_), None) => std::cmp::Ordering::Greater,
        (None, Some(_)) => std::cmp::Ordering::Less,
        (None, None) => a.candidate_id.cmp(&b.candidate_id),
    }
}

fn to_best(eval: &RawExploreEval) -> Option<DashboardBest> {
    Some(DashboardBest {
        candidate_id: eval.candidate_id,
        sharpe: finite(eval.sharpe)?,
        net_pnl: eval.net_pnl.clone(),
        max_drawdown_bps: eval.max_drawdown_bps,
        trades: eval.trades,
        updated_ms: eval.updated_ms,
    })
}

impl ArenaStore {
    /// Latest night's parsed plan metadata (allowlisted fields only, never raw
    /// planner prose).
    pub fn dashboard_latest_plan(&self) -> Result<Option<DashboardNightPlan>> {
        let Some(&night) = self.recent_nights(1)?.first() else {
            return Ok(None);
        };
        Ok(self.day(night)?.as_ref().map(parse_plan))
    }

    /// Full 5-arena live dashboard projection in `ArenaId::ALL` order.
    pub fn dashboard_arenas(&self) -> Result<Vec<DashboardArena>> {
        let promotions = self.promotions()?;
        let mut out = Vec::with_capacity(ArenaId::ALL.len());
        for arena in ArenaId::ALL {
            out.push(self.dashboard_arena(arena, &promotions)?);
        }
        Ok(out)
    }

    fn latest_explore_engine(&self, partition_id: i64) -> Result<Option<String>> {
        Ok(self
            .db
            .query_row(
                "SELECT engine_sha256 FROM evaluation
                 WHERE partition_id=?1 AND tier='explore'
                 ORDER BY updated_ms DESC, id DESC LIMIT 1",
                [partition_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    fn cohort_explore_evals(
        &self,
        partition_id: i64,
        engine_sha256: &str,
    ) -> Result<Vec<RawExploreEval>> {
        let mut stmt = self.db.prepare(
            "SELECT id, candidate_id, state, net_pnl, sharpe, max_drawdown_bps, trades,
                    verdict, reason, created_ms, updated_ms
             FROM evaluation
             WHERE partition_id=?1 AND tier='explore' AND engine_sha256=?2
             ORDER BY updated_ms ASC, id ASC",
        )?;
        let rows = stmt
            .query_map(params![partition_id, engine_sha256], |r| {
                let trades: Option<i64> = r.get(6)?;
                Ok(RawExploreEval {
                    id: r.get(0)?,
                    candidate_id: r.get(1)?,
                    state: r.get(2)?,
                    net_pnl: r.get(3)?,
                    sharpe: r.get(4)?,
                    max_drawdown_bps: r.get(5)?,
                    trades: trades.and_then(|v| u64::try_from(v).ok()),
                    verdict: r.get(7)?,
                    reason: r.get(8)?,
                    created_ms: r.get(9)?,
                    updated_ms: r.get(10)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn partition_validate_evals(&self, partition_id: i64) -> Result<Vec<RawValidateEval>> {
        let mut stmt = self.db.prepare(
            "SELECT candidate_id, state, reason, updated_ms
             FROM evaluation
             WHERE partition_id=?1 AND tier='validate'
             ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map([partition_id], |r| {
                Ok(RawValidateEval {
                    candidate_id: r.get(0)?,
                    state: r.get(1)?,
                    reason: r.get(2)?,
                    updated_ms: r.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn arena_candidates_raw(&self, arena: ArenaId) -> Result<Vec<CandidateRow>> {
        let mut stmt = self.db.prepare(
            "SELECT id, arena, source_path, source_sha256, params_sha256, parent_id,
                    idea_id, family, family_hint, frozen_ms
             FROM candidate WHERE arena=?1 ORDER BY id DESC",
        )?;
        let rows = stmt
            .query_map([arena.as_str()], |r| {
                Ok(CandidateRow {
                    id: r.get(0)?,
                    arena: promotion::parse(r, 1)?,
                    source_path: r.get(2)?,
                    source_sha256: r.get(3)?,
                    params_sha256: r.get(4)?,
                    parent_id: r.get(5)?,
                    idea_id: r.get(6)?,
                    family: r.get(7)?,
                    family_hint: r.get(8)?,
                    frozen_ms: r.get(9)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn dashboard_arena(&self, arena: ArenaId, promotions: &[Promotion]) -> Result<DashboardArena> {
        let (lifetime_trials, prior_effective) = self.arena_ledger(arena)?;
        let active = self.active_partition(arena)?;
        let mut promotion_counts = DashboardPromotionCounts::default();
        let mut promo_by_candidate: BTreeMap<i64, PromotionState> = BTreeMap::new();
        for p in promotions.iter().filter(|p| p.arena == arena) {
            promo_by_candidate.insert(p.candidate_id, p.state);
            match p.state {
                PromotionState::Forward => promotion_counts.forward += 1,
                PromotionState::Eligible => promotion_counts.eligible += 1,
                PromotionState::Probation => promotion_counts.probation += 1,
                PromotionState::Demoted => promotion_counts.demoted += 1,
                PromotionState::Retired => promotion_counts.retired += 1,
            }
        }

        let mut explore = DashboardExplore::default();
        let mut explore_by_candidate: BTreeMap<i64, RawExploreEval> = BTreeMap::new();
        let mut validate_by_candidate: BTreeMap<i64, DashboardCandidateValidate> = BTreeMap::new();
        let mut family_looks: BTreeMap<i64, u32> = BTreeMap::new();

        let partition = if let Some(p) = active {
            let looks = self.looks(p.id)?;
            let mut looked_candidates = BTreeSet::new();
            for look in looks {
                looked_candidates.insert(look.candidate_id);
                if let Some(fam) = look.family {
                    *family_looks.entry(fam).or_default() += 1;
                }
                validate_by_candidate.insert(
                    look.candidate_id,
                    DashboardCandidateValidate {
                        state: if look.passed {
                            "passed".into()
                        } else {
                            "rejected".into()
                        },
                        passed: Some(look.passed),
                        reason: Some(look.reason),
                        at_ms: Some(look.at_ms),
                    },
                );
            }
            let val_evals = self.partition_validate_evals(p.id)?;
            let mut reserved_set = BTreeSet::new();
            for ev in val_evals {
                if !looked_candidates.contains(&ev.candidate_id) {
                    if matches!(ev.state.as_str(), "reserved" | "running") {
                        reserved_set.insert(ev.candidate_id);
                    }
                    // Never expose validation scores or evidence_blob; only state/reason/at_ms.
                    let safe_reason = if ev.state == "scored" {
                        None
                    } else {
                        ev.reason
                    };
                    validate_by_candidate.insert(
                        ev.candidate_id,
                        DashboardCandidateValidate {
                            state: ev.state,
                            passed: None,
                            reason: safe_reason,
                            at_ms: Some(ev.updated_ms),
                        },
                    );
                }
            }
            if let Some(engine) = self.latest_explore_engine(p.id)? {
                let evals = self.cohort_explore_evals(p.id, &engine)?;
                let mut scored_refs: Vec<&RawExploreEval> = Vec::new();
                for ev in &evals {
                    match ev.state.as_str() {
                        "scored" => {
                            explore.scored += 1;
                            if ev.verdict.as_deref() == Some("pass") {
                                explore.passed += 1;
                            } else {
                                explore.rejected += 1;
                            }
                            scored_refs.push(ev);
                        }
                        "invalid" => explore.invalid += 1,
                        "failed" => explore.failed += 1,
                        "reserved" | "running" => explore.pending += 1,
                        _ => {}
                    }
                }
                explore.best = scored_refs
                    .iter()
                    .copied()
                    .filter(|e| finite(e.sharpe).is_some())
                    .max_by(|a, b| compare_best(a, b))
                    .and_then(to_best);
                explore.best_passing = scored_refs
                    .iter()
                    .copied()
                    .filter(|e| e.verdict.as_deref() == Some("pass") && finite(e.sharpe).is_some())
                    .max_by(|a, b| compare_best(a, b))
                    .and_then(to_best);
                explore.trajectory = build_trajectory(&scored_refs);
                for ev in evals {
                    explore_by_candidate.insert(ev.candidate_id, ev);
                }
            }
            let validate_ranges = p
                .spec
                .validate
                .iter()
                .map(|r| DashboardValidateRange {
                    from: r.from,
                    to: r.to,
                    historical_challenge: p.spec.historical_challenge(*r),
                })
                .collect();
            Some(DashboardPartition {
                id: p.id,
                version: p.version,
                opened_ms: p.opened_ms,
                explore: p.spec.explore,
                validate: validate_ranges,
                looks_used: p.looks_used,
                look_budget: p.look_budget,
                looks_reserved: reserved_set.len() as u32,
            })
        } else {
            None
        };

        let raw_candidates = self.arena_candidates_raw(arena)?;
        let mut family_map: BTreeMap<i64, FamilyAcc> = BTreeMap::new();
        let mut candidates: Vec<DashboardCandidate> = Vec::new();
        for c in raw_candidates {
            let ex = explore_by_candidate.remove(&c.id);
            let val = validate_by_candidate.remove(&c.id);
            let promo = promo_by_candidate.get(&c.id).copied();
            if partition.is_some() && ex.is_none() && val.is_none() && promo.is_none() {
                continue;
            }
            if let Some(fam) = c.family
                && let Some(ev) = ex.as_ref().filter(|e| e.state == "scored")
            {
                let entry = family_map.entry(fam).or_default();
                entry.scored += 1;
                let passed = ev.verdict.as_deref() == Some("pass");
                if passed {
                    entry.passed += 1;
                }
                if let Some(s) = finite(ev.sharpe) {
                    let replace = match entry.best {
                        None => true,
                        Some((prev_pass, prev_s, prev_id)) => {
                            (passed, s, std::cmp::Reverse(c.id))
                                > (prev_pass, prev_s, std::cmp::Reverse(prev_id))
                        }
                    };
                    if replace {
                        entry.best = Some((passed, s, c.id));
                    }
                } else if entry.best.is_none() {
                    entry.best = Some((passed, f64::NEG_INFINITY, c.id));
                }
            }
            let explore_view = ex.map(|ev| {
                let score = (ev.state == "scored").then(|| DashboardExploreScore {
                    sharpe: finite(ev.sharpe),
                    net_pnl: ev.net_pnl,
                    max_drawdown_bps: ev.max_drawdown_bps,
                    trades: ev.trades,
                });
                DashboardCandidateExplore {
                    state: ev.state,
                    created_ms: ev.created_ms,
                    updated_ms: ev.updated_ms,
                    verdict: ev.verdict,
                    reason: ev.reason,
                    score,
                }
            });
            candidates.push(DashboardCandidate {
                id: c.id,
                parent_id: c.parent_id,
                idea_id: c.idea_id,
                family: c.family,
                family_hint: c.family_hint,
                source_path: sanitize_relative_path(&c.source_path),
                frozen_ms: c.frozen_ms,
                explore: explore_view,
                validate: val,
                promotion: promo,
            });
        }
        candidates.sort_by(|a, b| {
            let a_pass = a
                .explore
                .as_ref()
                .and_then(|e| e.verdict.as_deref())
                .is_some_and(|v| v == "pass");
            let b_pass = b
                .explore
                .as_ref()
                .and_then(|e| e.verdict.as_deref())
                .is_some_and(|v| v == "pass");
            let a_sharpe = a.explore.as_ref().and_then(|e| e.score.as_ref()?.sharpe);
            let b_sharpe = b.explore.as_ref().and_then(|e| e.score.as_ref()?.sharpe);
            let a_pnl = a
                .explore
                .as_ref()
                .and_then(|e| parse_pnl(e.score.as_ref()?.net_pnl.as_deref()));
            let b_pnl = b
                .explore
                .as_ref()
                .and_then(|e| parse_pnl(e.score.as_ref()?.net_pnl.as_deref()));
            b_pass
                .cmp(&a_pass)
                .then_with(|| match (b_sharpe, a_sharpe) {
                    (Some(x), Some(y)) => x.total_cmp(&y),
                    (Some(_), None) => std::cmp::Ordering::Greater,
                    (None, Some(_)) => std::cmp::Ordering::Less,
                    (None, None) => std::cmp::Ordering::Equal,
                })
                .then_with(|| match (b_pnl, a_pnl) {
                    (Some(x), Some(y)) => x.total_cmp(&y),
                    (Some(_), None) => std::cmp::Ordering::Greater,
                    (None, Some(_)) => std::cmp::Ordering::Less,
                    (None, None) => std::cmp::Ordering::Equal,
                })
                .then_with(|| a.id.cmp(&b.id))
        });
        candidates.truncate(MAX_ARENA_CANDIDATES);

        for fam in family_looks.keys().copied().collect::<Vec<_>>() {
            family_map.entry(fam).or_default();
        }
        let mut families: Vec<DashboardFamily> = family_map
            .into_iter()
            .map(|(family, acc)| DashboardFamily {
                family,
                scored: acc.scored,
                passed: acc.passed,
                looks_used: family_looks.get(&family).copied().unwrap_or(0),
                best_candidate_id: acc.best.map(|(_, _, id)| id),
                best_sharpe: acc.best.and_then(|(_, s, _)| s.is_finite().then_some(s)),
            })
            .collect();
        families.sort_by(|a, b| {
            b.passed
                .cmp(&a.passed)
                .then_with(|| match (b.best_sharpe, a.best_sharpe) {
                    (Some(x), Some(y)) => x.total_cmp(&y),
                    (Some(_), None) => std::cmp::Ordering::Greater,
                    (None, Some(_)) => std::cmp::Ordering::Less,
                    (None, None) => std::cmp::Ordering::Equal,
                })
                .then_with(|| b.scored.cmp(&a.scored))
                .then_with(|| a.family.cmp(&b.family))
        });

        let mut all_ideas = self.ideas(
            Some(arena),
            &[
                IdeaStatus::Testing,
                IdeaStatus::Open,
                IdeaStatus::Promising,
                IdeaStatus::Blocked,
                IdeaStatus::Exhausted,
            ],
        )?;
        all_ideas.sort_by(|(id_a, a), (id_b, b)| {
            idea_status_rank(a.status)
                .cmp(&idea_status_rank(b.status))
                .then_with(|| b.updated_ms.cmp(&a.updated_ms))
                .then_with(|| id_b.cmp(id_a))
        });
        let ideas = all_ideas
            .into_iter()
            .take(MAX_ARENA_IDEAS)
            .map(|(id, i)| DashboardIdea {
                id,
                arena: i.arena,
                move_kind: i.move_kind,
                path: i.path.as_deref().map(sanitize_relative_path),
                family_hint: i.family_hint,
                hypothesis: i.hypothesis,
                falsifier: i.falsifier,
                parent_candidate: i.parent_candidate,
                max_variants: i.max_variants,
                status: i.status,
                note: i.note,
                night: i.night_id,
                created_ms: i.created_ms,
                updated_ms: i.updated_ms,
            })
            .collect();

        Ok(DashboardArena {
            arena,
            partition,
            lifetime_trials,
            prior_effective,
            explore,
            candidates,
            families,
            promotion_counts,
            ideas,
        })
    }

    /// Up to `limit` newest research nights with per-arena breakdown and
    /// safely parsed plan metadata.
    pub fn dashboard_nights(&self, limit: usize) -> Result<Vec<DashboardNight>> {
        let recent = self.recent_nights(limit)?;
        if recent.is_empty() {
            return Ok(Vec::new());
        }
        // Aggregate per-(night, arena) event counts in one scan over the
        // returned nights.
        let mut counts: BTreeMap<(String, String), NightEventCounts> = BTreeMap::new();
        let oldest = recent.last().map(ToString::to_string).unwrap_or_default();
        let mut stmt = self.db.prepare(
            "SELECT night_id, arena, event_kind, reason
             FROM research_event
             WHERE night_id IS NOT NULL AND arena IS NOT NULL AND night_id >= ?1",
        )?;
        let mut rows = stmt.query([oldest])?;
        while let Some(r) = rows.next()? {
            let night_id: String = r.get(0)?;
            let arena: String = r.get(1)?;
            let kind: String = r.get(2)?;
            let reason: Option<String> = r.get(3)?;
            let entry = counts.entry((night_id, arena)).or_default();
            match kind.as_str() {
                "explore_scored" => {
                    entry.explore_scored += 1;
                    if reason.as_deref() == Some("passed") {
                        entry.explore_passed += 1;
                    }
                }
                "validation_queued" => entry.validation_queued += 1,
                "validation_looked" => entry.validation_looked += 1,
                "promoted_forward" => entry.promoted_forward += 1,
                _ => {}
            }
        }

        let mut out = Vec::with_capacity(recent.len());
        for night in recent {
            let Some(day) = self.day(night)? else {
                continue;
            };
            let night_key = night.to_string();
            let explore_total: i64 = day.counters["explore"]
                .as_object()
                .map_or(0, |m| m.values().filter_map(Value::as_i64).sum());
            let mut arenas = Vec::with_capacity(ArenaId::ALL.len());
            for arena in ArenaId::ALL {
                let key = arena.as_str();
                let c = counts
                    .get(&(night_key.clone(), key.to_owned()))
                    .copied()
                    .unwrap_or_default();
                let quota = day.quotas[arena_index(arena)].explore;
                let explore_spent = day.counters["explore"][key].as_i64().unwrap_or(0);
                let blocked = day.counters["blocked"][key].as_str().map(str::to_owned);
                arenas.push(DashboardNightArena {
                    arena,
                    quota,
                    explore_spent,
                    explore_scored: c.explore_scored,
                    explore_passed: c.explore_passed,
                    validation_queued: c.validation_queued,
                    validation_looked: c.validation_looked,
                    promoted_forward: c.promoted_forward,
                    blocked,
                });
            }
            let plan = parse_plan(&day);
            out.push(DashboardNight {
                night,
                kind: day.night.kind,
                plan_state: day.plan_state,
                replans: day.replans,
                goal_turns: day.counters["goal_turns"].as_i64().unwrap_or(0),
                blocking_reason: day.stop_reason,
                blocked_arenas: day.counters["blocked"].clone(),
                quotas: day.quotas,
                explore: day.counters["explore"].clone(),
                backtests: DashboardNightBacktests {
                    total: explore_total,
                },
                progressed: explore_total > 0,
                plan,
                arenas,
            });
        }
        Ok(out)
    }

    /// Historical Explore trajectories across partitions for every arena in
    /// `ArenaId::ALL` order.
    pub fn dashboard_trajectories(&self) -> Result<Vec<DashboardArenaTrajectory>> {
        let mut out = Vec::with_capacity(ArenaId::ALL.len());
        for arena in ArenaId::ALL {
            let mut stmt = self.db.prepare(
                "SELECT id, version, opened_ms, retired_ms, looks_used, look_budget
                 FROM partition WHERE arena=?1 ORDER BY version ASC",
            )?;
            let part_rows = stmt
                .query_map([arena.as_str()], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                        r.get::<_, u32>(4)?,
                        r.get::<_, u32>(5)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut partitions = Vec::with_capacity(part_rows.len());
            for (partition_id, partition_version, opened_ms, retired_ms, looks_used, look_budget) in
                part_rows
            {
                let (scored, passed, points) =
                    if let Some(engine) = self.latest_explore_engine(partition_id)? {
                        let evals = self.cohort_explore_evals(partition_id, &engine)?;
                        let scored_refs: Vec<&RawExploreEval> =
                            evals.iter().filter(|e| e.state == "scored").collect();
                        let passed_count = scored_refs
                            .iter()
                            .filter(|e| e.verdict.as_deref() == Some("pass"))
                            .count() as u32;
                        let pts = build_trajectory(&scored_refs);
                        (scored_refs.len() as u32, passed_count, pts)
                    } else {
                        (0, 0, Vec::new())
                    };
                partitions.push(DashboardPartitionTrajectory {
                    partition_id,
                    partition_version,
                    opened_ms,
                    retired_ms,
                    looks_used,
                    look_budget,
                    scored,
                    passed,
                    points,
                });
            }
            out.push(DashboardArenaTrajectory { arena, partitions });
        }
        Ok(out)
    }

    /// Forward-test summary for every promotion, read-only.
    pub fn dashboard_forward_tests(&self) -> Result<Vec<DashboardForwardTest>> {
        let mut histories = self.forward_histories()?;
        let mut out = Vec::new();
        for p in self.promotions()? {
            let rows = histories.remove(&p.candidate_id).unwrap_or_default();
            let net: f64 = rows.iter().map(|r| r.net_pnl.to_f64()).sum();
            let sessions = rows.len();
            out.push(DashboardForwardTest {
                candidate_id: p.candidate_id,
                arena: p.arena,
                strategy_id: p.strategy_id,
                state: p.state,
                reason: p.reason,
                since_ms: p.since_ms,
                sessions,
                trades: rows.iter().map(|r| r.trades).sum(),
                forward_net: net,
                forward_mean: if sessions == 0 {
                    0.0
                } else {
                    net / sessions as f64
                },
                expected_daily_net: p.expected_daily_net,
                expected_sd: p.expected_sd,
                worst_drawdown_bps: rows.iter().map(|r| r.max_drawdown_bps).max(),
                statistically_confirmed: statistically_confirmed(&rows),
            });
        }
        Ok(out)
    }
}
