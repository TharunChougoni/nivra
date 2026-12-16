//! The five-arena protocol in the engine: partitions, the Explore tier the
//! research lane calls freely within its quota, and the scarce Validate tier
//! that answers one bit. Market data is only ever read through an
//! [`ArenaRunner`]; every verdict comes from `nivra_core::research`.
use super::runner::{ArenaRunner, Ran, Run};
use super::settings::AutoresearchSettings;
use crate::runtime::planner::PlannerConfig;
use crate::runtime::{Config, Result};
use chrono::{Months, NaiveDate};
use nivra_core::finance::Amount;
use nivra_core::research::*;
use nivra_core::time::ist_date;
use nivra_store::research_memory::Store;
use nivra_store::research_v3::{
    ActivePartition, ArenaStore, Candidate, CandidateRow, EvaluationKey, EvaluationRow, IdeaStatus,
    Promotion, ResearchEvent, Score, TierGrant,
};
use serde::Deserialize;
use serde_json::{Value, json};

/// What every arena operation reads: the host, the loop's settings and the
/// engines behind the runner seam.
pub(crate) struct Ctx<'a> {
    pub c: &'a Config,
    pub cfg: &'a PlannerConfig,
    pub settings: &'a AutoresearchSettings,
    pub runner: &'a dyn ArenaRunner,
    pub now: i64,
    pub stop: &'a dyn Fn() -> bool,
}

/// `ArenaId::ALL` order, for quota arrays.
pub(crate) fn index(arena: ArenaId) -> usize {
    ArenaId::ALL
        .iter()
        .position(|a| *a == arena)
        .expect("every arena is listed")
}

/// Canonical JSON for hashing: keys sorted, compact.
pub(crate) fn canonical(value: &Value) -> Result<Vec<u8>> {
    let mut value = value.clone();
    value.sort_all_objects();
    Ok(serde_json::to_vec(&value)?)
}

fn amount(value: f64) -> Result<Amount> {
    Ok(Amount::parse(&format!("{:.2}", value))?)
}

fn event(arenas: &ArenaStore, e: ResearchEvent<'_>) {
    // The event log is diagnostic history: a write failure never undoes the
    // transition it describes.
    let _ = arenas.append_event(&e);
}

// ---------------------------------------------------------------- partitions

/// The partition an arena should be on, as of `last_sealed`: the newest
/// `validate_months` held out, everything from `history_from` before it
/// explored, and for options the pinned 2017–2020 challenge beside the
/// recent block.
pub(crate) fn partition_spec(
    c: &Config,
    settings: &AutoresearchSettings,
    arena: ArenaId,
    last_sealed: NaiveDate,
) -> Result<PartitionSpec> {
    let s = settings.arena(arena);
    let validate_from = last_sealed
        .checked_sub_months(Months::new(s.validate_months))
        .and_then(|d| d.succ_opt())
        .ok_or("partition_range_invalid")?;
    let explore_to = validate_from.pred_opt().ok_or("partition_range_invalid")?;
    if explore_to <= s.history_from {
        return Err("partition_history_too_short".into());
    }
    let mut validate = vec![DateRange {
        from: validate_from,
        to: last_sealed,
    }];
    if arena.slot().is_some() && s.challenge().is_some() {
        validate.push(DateRange {
            from: NaiveDate::from_ymd_opt(2017, 1, 16).expect("valid date"),
            to: NaiveDate::from_ymd_opt(2020, 12, 31).expect("valid date"),
        });
    }
    let costs = match arena.slot() {
        None => json!(c.paper_costs),
        Some(_) => json!(
            c.paper_costs_by_segment
                .get(&nivra_core::market::Segment::NseFo)
        ),
    };
    // Changing replay terms must invalidate every cached Explore score.
    let costs = json!({"costs":costs,"spread_bps":s.spread_bps,"validate_months":s.validate_months,
        "decision_latency_ms":s.decision_latency_ms,"universe_size":s.universe_size});
    let mut release_refs = s.release_refs.clone();
    release_refs.sort();
    let spec = PartitionSpec {
        arena,
        explore: DateRange {
            from: s.history_from,
            to: explore_to,
        },
        validate,
        instrument_split: s.instrument_split.clone(),
        look_budget: s.look_budget,
        release_refs,
        costs_sha256: nivra_core::hash::sha256_hex(&canonical(&costs)?),
        gate_version: 1,
    };
    spec.validate()?;
    Ok(spec)
}

/// Whether the active partition must roll, and why: its looks are spent,
/// `roll_months` of new sealed data accrued, or its frozen terms changed.
fn roll_reason(
    active: &ActivePartition,
    want: &PartitionSpec,
    roll_months: u32,
) -> Option<&'static str> {
    let recent_to = active.spec.validate.iter().map(|r| r.to).max()?;
    let spec = &active.spec;
    if active.looks_used >= active.look_budget {
        (want.validate[0].to > recent_to).then_some("looks_spent")
    } else if recent_to
        .checked_add_months(Months::new(roll_months))
        .is_some_and(|due| want.validate[0].to >= due)
    {
        Some("new_data")
    } else if spec.explore.from != want.explore.from
        || spec.look_budget != want.look_budget
        || spec.costs_sha256 != want.costs_sha256
        || spec.release_refs != want.release_refs
        || spec
            .instrument_split
            .as_ref()
            .map(|s| (&s.salt, s.explore_mod))
            != want
                .instrument_split
                .as_ref()
                .map(|s| (&s.salt, s.explore_mod))
        || spec.validate.len() != want.validate.len()
        || want.validate[0].to < recent_to
    {
        Some("terms_changed")
    } else {
        None
    }
}

/// Open or roll each enabled arena's partition. One arena's missing history
/// is its own blocker and never stops the others: it is returned by arena.
pub(crate) fn ensure_partitions(
    x: &Ctx<'_>,
    arenas: &mut ArenaStore,
    night: NaiveDate,
    last_sealed: NaiveDate,
) -> Result<Vec<(ArenaId, String)>> {
    let mut blocked = Vec::new();
    for arena in ArenaId::ALL {
        let s = x.settings.arena(arena);
        if !s.enabled {
            continue;
        }
        let sealed = match x.runner.data_max_date(x.c, arena, &s) {
            Ok(Some(max_date)) => last_sealed.min(max_date),
            Ok(None) => last_sealed,
            Err(error) => {
                blocked.push((
                    arena,
                    crate::runtime::harness::failure_reason(error.as_ref()),
                ));
                continue;
            }
        };
        let want = match partition_spec(x.c, x.settings, arena, sealed) {
            Ok(spec) => spec,
            Err(error) => {
                blocked.push((
                    arena,
                    crate::runtime::harness::failure_reason(error.as_ref()),
                ));
                continue;
            }
        };
        let reason = match arenas.active_partition(arena)? {
            None => Some("opened"),
            Some(active) => roll_reason(&active, &want, s.roll_months),
        };
        if let Some(reason) = reason {
            let id = arenas.roll_partition(&want, reason, x.now)?;
            event(
                arenas,
                ResearchEvent {
                    night_id: Some(night),
                    arena: Some(arena),
                    entity_kind: "partition",
                    entity_id: &id.to_string(),
                    event_kind: "partition_rolled",
                    reason: Some(reason),
                    body: Some(&json!({"explore":want.explore,"validate":want.validate})),
                    at_ms: x.now,
                },
            );
        }
    }
    Ok(blocked)
}

// ---------------------------------------------------------------- explore

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EvaluateArgs {
    pub arena: ArenaId,
    pub source_path: String,
    /// A JSON object encoded as a string.
    pub params: String,
    pub parent_candidate: Option<i64>,
    pub idea_id: Option<i64>,
}

/// The JSON blob kept beside a score: the evidence the gates read, the
/// engine's diagnostics and the registration report's digest.
fn blob(store: &Store, ran: &Ran) -> Result<Value> {
    let report = ran
        .report
        .as_deref()
        .map(|bytes| store.put_object(bytes))
        .transpose()?;
    Ok(
        json!({"evidence":ran.evidence,"diagnostics":ran.diagnostics,
        "summary":ran.summary,"report_sha256":report}),
    )
}

pub(crate) fn evidence_of(blob: Option<&str>) -> Result<Evidence> {
    let value: Value = serde_json::from_str(blob.ok_or("evaluation_evidence_missing")?)?;
    Ok(serde_json::from_value(value["evidence"].clone())?)
}
fn evidence_and_summary_of(blob: Option<&str>) -> Result<(Evidence, Value)> {
    let value: Value = serde_json::from_str(blob.ok_or("evaluation_evidence_missing")?)?;
    let evidence = serde_json::from_value(value["evidence"].clone())?;
    Ok((
        evidence,
        value.get("summary").cloned().unwrap_or(Value::Null),
    ))
}

/// The minimal projection of a stored evidence blob the Explore loop reads for
/// cluster and duplicate checks. Unknown fields (folds, scenarios, diagnostics,
/// summaries) are skipped without building a `Value` tree.
#[derive(Deserialize)]
struct StoredEvidence {
    daily: Vec<(NaiveDate, Amount)>,
    capital: Amount,
}
#[derive(Deserialize)]
struct StoredBlob {
    evidence: StoredEvidence,
}
fn stored_daily_returns(blob: Option<&str>) -> Result<Vec<(NaiveDate, f64)>> {
    let parsed: StoredBlob = serde_json::from_str(blob.ok_or("evaluation_evidence_missing")?)?;
    let capital = parsed.evidence.capital.to_f64();
    Ok(parsed
        .evidence
        .daily
        .into_iter()
        .map(|(day, pnl)| {
            (
                day,
                if capital > 0. {
                    pnl.to_f64() / capital
                } else {
                    0.
                },
            )
        })
        .collect())
}
fn duplicate_target(reason: &str) -> Option<i64> {
    reason.strip_prefix("duplicate_of_candidate:")?.parse().ok()
}

/// A compact view of the evaluator summary for the research model: the
/// rejection mix, exits, fees and gross P&L, worst drawdown episode, yearly
/// drawdowns and failure counts, without trade logs or reports.
fn compact_summary(summary: &Value, failures: u64) -> Value {
    let metrics = summary
        .get("normal_spread")
        .filter(|value| value.is_object())
        .unwrap_or(summary);
    let mut out = serde_json::Map::new();
    for key in [
        "entry_rejections",
        "exits",
        "fees",
        "gross_pnl",
        "net_pnl",
        "trades",
        "wins",
        "losses",
        "entries",
        "buy_signals",
        "worst_drawdown",
        "yearly",
        "strategy_failures",
        "proxy",
        "fills",
        "double_spread_fills",
        "sessions",
        "mode",
    ] {
        if let Some(value) = metrics.get(key) {
            out.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(double) = summary
        .get("double_spread")
        .filter(|value| value.is_object())
    {
        let mut compact = serde_json::Map::new();
        for key in [
            "net_pnl",
            "max_drawdown_bps",
            "trades",
            "entry_rejections",
            "exits",
            "fees",
            "gross_pnl",
            "strategy_failures",
            "worst_drawdown",
        ] {
            if let Some(value) = double.get(key) {
                compact.insert(key.to_owned(), value.clone());
            }
        }
        out.insert("double_spread".into(), Value::Object(compact));
    }
    out.insert("failures".into(), json!(failures));
    let first_failure = metrics
        .get("strategy_failures")
        .and_then(Value::as_object)
        .and_then(|map| {
            map.iter().next().map(
                |(code, count)| json!({"kind": "strategy_failure", "code": code, "count": count}),
            )
        })
        .or_else(|| {
            metrics
                .get("entry_rejections")
                .and_then(Value::as_object)
                .and_then(|map| {
                    map.iter().next().map(|(code, count)| {
                        json!({"kind": "entry_rejection", "code": code, "count": count})
                    })
                })
        });
    if let Some(value) = first_failure {
        out.insert("first_failure".into(), value);
    }
    Value::Object(out)
}

/// Families closed by PBO on active partitions, for `goal_status`.
pub(crate) fn closed_families(arenas: &ArenaStore) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for arena in ArenaId::ALL {
        let Some(partition) = arenas.active_partition(arena)? else {
            continue;
        };
        let mut by = std::collections::BTreeMap::<i64, (u32, u32, bool)>::new();
        for e in arenas.scored(partition.id, Tier::Explore)? {
            let family = arenas
                .candidate(e.candidate_id)?
                .and_then(|candidate| candidate.family)
                .unwrap_or(-e.candidate_id);
            let entry = by.entry(family).or_default();
            entry.0 += 1;
            entry.1 += u32::from(e.verdict.as_deref() == Some("pass"));
            entry.2 |= e.reason.as_deref() == Some("family_closed_pbo");
        }
        for (family, (variants, passes, closed)) in by {
            if closed {
                out.push(json!({
                    "arena": arena,
                    "family": family,
                    "variants": variants,
                    "explore_passes": passes,
                    "reason": "family_closed_pbo",
                }));
            }
        }
    }
    Ok(out)
}

/// Equal-weight blocks of daily returns on the dates every member shares:
/// rows are blocks, columns members. `None` when there is too little overlap.
fn blocks(members: &[&Vec<(NaiveDate, f64)>], count: usize) -> Option<Vec<Vec<f64>>> {
    let first = members.first()?;
    let dates: Vec<NaiveDate> = first
        .iter()
        .map(|r| r.0)
        .filter(|d| members.iter().all(|m| m.iter().any(|r| r.0 == *d)))
        .collect();
    if dates.len() < count * 2 {
        return None;
    }
    let size = dates.len() / count;
    Some(
        (0..count)
            .map(|b| {
                let span = &dates[b * size..(b + 1) * size];
                members
                    .iter()
                    .map(|m| {
                        m.iter()
                            .filter(|r| span.contains(&r.0))
                            .map(|r| r.1)
                            .sum::<f64>()
                    })
                    .collect()
            })
            .collect(),
    )
}

/// How tonight's evaluations stand against an arena's quota.
pub(crate) fn quota_left(
    arenas: &ArenaStore,
    night: NaiveDate,
    arena: ArenaId,
) -> Result<Option<u32>> {
    let Some(day) = arenas.day(night)? else {
        return Ok(None);
    };
    let spent = day.counters["explore"][arena.as_str()]
        .as_u64()
        .unwrap_or(0) as u32;
    Ok(Some(day.quotas[index(arena)].explore.saturating_sub(spent)))
}

/// Add `by` to one of tonight's counters.
pub(crate) fn count(
    arenas: &ArenaStore,
    night: NaiveDate,
    path: &[&str],
    by: i64,
    now: i64,
) -> Result<()> {
    let Some(mut day) = arenas.day(night)? else {
        return Ok(());
    };
    let mut at = &mut day.counters;
    for key in &path[..path.len() - 1] {
        if !at[*key].is_object() {
            at[*key] = json!({});
        }
        at = &mut at[*key];
    }
    let last = path[path.len() - 1];
    at[last] = json!(at[last].as_i64().unwrap_or(0) + by);
    day.updated_ms = now.max(day.updated_ms);
    arenas.upsert_day(&day)?;
    Ok(())
}

/// A repeat answer for a candidate whose behavior already matches a scored
/// candidate on this partition.
fn duplicate_report(
    arenas: &ArenaStore,
    partition: &ActivePartition,
    duplicate: &EvaluationRow,
) -> Result<Value> {
    let (evidence, summary) = evidence_and_summary_of(duplicate.evidence_blob.as_deref())?;
    let compact = compact_summary(&summary, evidence.failures);
    let mut answer = report(
        arenas,
        partition,
        &ReportInput {
            candidate_id: duplicate.candidate_id,
            evidence: &evidence,
            summary: compact,
            passed: duplicate.verdict.as_deref() == Some("pass"),
            reason: duplicate.reason.as_deref().unwrap_or(""),
            diagnostics: Value::Null,
        },
    )?;
    answer["repeat"] = json!(true);
    answer["duplicate_of_candidate"] = json!(duplicate.candidate_id);
    Ok(answer)
}

/// Run one Explore evaluation and answer with its full diagnostics.
pub(crate) fn evaluate(
    x: &Ctx<'_>,
    store: &mut Store,
    arenas: &mut ArenaStore,
    generation: i64,
    night: NaiveDate,
    a: &EvaluateArgs,
) -> Result<Value> {
    let s = x.settings.arena(a.arena);
    if !s.enabled {
        return Err("arena_disabled".into());
    }
    let partition = arenas
        .active_partition(a.arena)?
        .ok_or("partition_missing")?;
    let source = super::read_script(x.c, x.cfg, &a.source_path)?;
    let params: Value = serde_json::from_str(&a.params).map_err(|_| "research_params_invalid")?;
    if !params.is_object() {
        return Err("research_params_invalid".into());
    }
    let idea = match a.idea_id {
        Some(id) => Some(
            arenas
                .idea(id)?
                .filter(|idea| idea.arena == a.arena)
                .ok_or("research_idea_unknown")?,
        ),
        None => None,
    };
    let source_sha256 = store.put_object(source.as_bytes())?;
    let params_sha256 = store.put_object(&canonical(&params)?)?;
    let engine = x.runner.engine_sha256(a.arena);
    if let (Some(id), Some(max)) = (a.idea_id, idea.as_ref().and_then(|i| i.max_variants)) {
        let repeat = match arenas.candidate_for(a.arena, &source_sha256, &params_sha256)? {
            Some(candidate_id) => {
                match arenas.evaluation(candidate_id, partition.id, Tier::Explore)? {
                    Some(e) if e.engine_sha256 == engine && e.state == "scored" => true,
                    Some(e) if e.engine_sha256 == engine && e.state == "invalid" => e
                        .reason
                        .as_deref()
                        .and_then(duplicate_target)
                        .is_some_and(|duplicate| {
                            arenas
                                .evaluation(duplicate, partition.id, Tier::Explore)
                                .ok()
                                .flatten()
                                .is_some_and(|d| d.engine_sha256 == engine && d.state == "scored")
                        }),
                    _ => false,
                }
            }
            None => false,
        };
        let used = arenas.idea_variants_used(id)?;
        if !repeat && used >= max {
            let body = json!({"max_variants": max, "used": used, "remaining": 0});
            event(
                arenas,
                ResearchEvent {
                    night_id: Some(night),
                    arena: Some(a.arena),
                    entity_kind: "idea",
                    entity_id: &id.to_string(),
                    event_kind: "idea_variants_spent",
                    reason: Some("idea_variants_spent"),
                    body: Some(&body),
                    at_ms: x.now,
                },
            );
            return Err("idea_variants_spent".into());
        }
    }
    let parent = a
        .parent_candidate
        .or(idea.as_ref().and_then(|i| i.parent_candidate));
    let candidate_id = arenas
        .freeze_candidate(&Candidate {
            arena: a.arena,
            source_path: &a.source_path,
            source_sha256: &source_sha256,
            params_sha256: &params_sha256,
            parent_id: parent,
            idea_id: a.idea_id,
            family_hint: idea.as_ref().and_then(|i| i.family_hint.as_deref()),
            frozen_ms: x.now,
        })
        .map_err(|_| "research_parent_unavailable")?;
    if let Some(done) = arenas.evaluation(candidate_id, partition.id, Tier::Explore)?
        && done.engine_sha256 == engine
    {
        match done.state.as_str() {
            "scored" => {
                let (evidence, summary) = evidence_and_summary_of(done.evidence_blob.as_deref())?;
                let compact = compact_summary(&summary, evidence.failures);
                let mut answer = report(
                    arenas,
                    &partition,
                    &ReportInput {
                        candidate_id,
                        evidence: &evidence,
                        summary: compact,
                        passed: done.verdict.as_deref() == Some("pass"),
                        reason: done.reason.as_deref().unwrap_or(""),
                        diagnostics: Value::Null,
                    },
                )?;
                answer["repeat"] = json!(true);
                return Ok(answer);
            }
            "invalid" => {
                if let Some(dup_id) = done.reason.as_deref().and_then(duplicate_target)
                    && let Some(duplicate) = arenas
                        .evaluation(dup_id, partition.id, Tier::Explore)?
                        .filter(|e| e.state == "scored" && e.engine_sha256 == engine)
                {
                    return duplicate_report(arenas, &partition, &duplicate);
                }
                let reason = done
                    .reason
                    .filter(|reason| duplicate_target(reason).is_none())
                    .unwrap_or_else(|| "evaluation_invalid".into());
                return Err(reason.into());
            }
            _ => {}
        }
    }
    if quota_left(arenas, night, a.arena)?.is_some_and(|left| left == 0) {
        return Err("arena_quota_spent".into());
    }
    let key_text = format!("explore:{candidate_id}:{}:{engine}", partition.id);
    if let Err(reason) =
        store.reserve_variant(&key_text, ist_date(x.now), &x.settings.day_limits(), x.now)?
    {
        return Err(reason.into());
    }
    let key = EvaluationKey {
        candidate_id,
        partition_id: partition.id,
        engine_sha256: &engine,
        lease_generation: generation,
    };
    let grant = TierGrant::explore(key);
    let evaluation = arenas.reserve_evaluation(&grant, x.now)?;
    count(arenas, night, &["explore", a.arena.as_str()], 1, x.now)?;
    if let Some(id) = a.idea_id
        && idea.as_ref().is_some_and(|i| i.status == IdeaStatus::Open)
    {
        let _ = arenas.update_idea(id, IdeaStatus::Testing, None, x.now);
    }
    let gates = x.settings.gates_for(a.arena);
    let ran = match x.runner.run(
        x.c,
        x.cfg,
        &Run {
            arena: a.arena,
            tier: Tier::Explore,
            spec: &partition.spec,
            settings: &s,
            gates: &gates,
            source: &source,
            params: &params,
        },
        x.stop,
    ) {
        Ok(ran) => ran,
        Err(error) => {
            let reason = crate::runtime::harness::failure_reason(error.as_ref());
            arenas.finish_unscored(
                evaluation,
                generation,
                unscored_state(&reason),
                &reason,
                x.now,
            )?;
            return Err(reason.into());
        }
    };
    let others = arenas
        .scored(partition.id, Tier::Explore)?
        .into_iter()
        .filter(|e| e.engine_sha256 == engine)
        .collect::<Vec<_>>();
    let candidate_returns = ran.evidence.daily_returns();
    let candidate_sharpe = ran.evidence.sharpe();
    let candidate_net = ran
        .evidence
        .scenario(SpreadScenario::Normal)
        .map_or(Amount::ZERO, |s| s.net_pnl);
    let mut duplicate = None;
    let mut series = Vec::with_capacity(others.len() + 1);
    let mut sharpes = Vec::new();
    for other in &others {
        let returns = stored_daily_returns(other.evidence_blob.as_deref())?;
        if duplicate.is_none()
            && other.trades == Some(ran.evidence.trades)
            && other.max_drawdown_bps == Some(ran.evidence.max_drawdown_bps)
            && other
                .net_pnl
                .as_deref()
                .and_then(|text| Amount::parse(text).ok())
                == Some(candidate_net)
            && other.sharpe == candidate_sharpe
            && returns == candidate_returns
        {
            duplicate = Some(other.clone());
        }
        series.push((other.candidate_id, returns));
        sharpes.extend(other.sharpe);
    }
    if let Some(duplicate) = duplicate {
        arenas.discard_duplicate_evaluation(&grant, duplicate.candidate_id, x.now)?;
        count(arenas, night, &["explore", a.arena.as_str()], -1, x.now)?;
        return duplicate_report(arenas, &partition, &duplicate);
    }
    series.push((candidate_id, candidate_returns));
    sharpes.extend(candidate_sharpe);
    let groups = cluster_returns(&series, CORRELATION_THRESHOLD);
    let (lifetime, prior) = arenas.arena_ledger(a.arena)?;
    let ledger = Ledger::clustered(lifetime, prior, &groups, sharpes);
    let group = groups
        .iter()
        .find(|g| g.contains(&candidate_id))
        .cloned()
        .unwrap_or_default();
    let parent_evidence = match parent {
        Some(parent) => arenas
            .evaluation(parent, partition.id, Tier::Explore)?
            .filter(|e| e.state == "scored" && e.engine_sha256 == engine)
            .map(|e| evidence_of(e.evidence_blob.as_deref()))
            .transpose()?,
        None => None,
    };
    let mut result = explore_gate(
        &ran.evidence,
        parent_evidence.as_ref(),
        parent,
        &ledger,
        &gates,
    );
    // A family whose variants overfit their own folds is closed: past eight
    // variants, a probability of backtest overfitting above one half refuses
    // every further variant.
    let members: Vec<&Vec<(NaiveDate, f64)>> = series
        .iter()
        .filter(|(id, _)| group.contains(id))
        .map(|(_, s)| s)
        .collect();
    let pbo = (members.len() >= 8)
        .then(|| blocks(&members, 8).and_then(|b| pbo_cscv(&b)))
        .flatten();
    if pbo.is_some_and(|p| p > 0.5) {
        let mut diagnostics = match result.diagnostics {
            Value::Object(map) => map,
            Value::Null => serde_json::Map::new(),
            other => {
                let mut map = serde_json::Map::new();
                map.insert("underlying".into(), other);
                map
            }
        };
        diagnostics.insert("pbo".into(), json!(pbo));
        result = GateResult {
            passed: false,
            reason: "family_closed_pbo",
            diagnostics: Value::Object(diagnostics),
        };
    }
    let body = blob(store, &ran)?;
    let passed = result.passed;
    let reason = result.reason;
    let gate = std::mem::take(&mut result.diagnostics);
    arenas.score_evaluation(
        &grant,
        &Score {
            net_pnl: candidate_net,
            sharpe: candidate_sharpe,
            max_drawdown_bps: ran.evidence.max_drawdown_bps,
            trades: ran.evidence.trades,
            evidence_blob: &body.to_string(),
            result: &result,
        },
        x.now,
    )?;
    arenas.cluster_ledger(key, &series, x.now)?;
    event(
        arenas,
        ResearchEvent {
            night_id: Some(night),
            arena: Some(a.arena),
            entity_kind: "candidate",
            entity_id: &candidate_id.to_string(),
            event_kind: "explore_scored",
            reason: Some(reason),
            body: None,
            at_ms: x.now,
        },
    );
    let summary = compact_summary(&ran.summary, ran.evidence.failures);
    let mut answer = report(
        arenas,
        &partition,
        &ReportInput {
            candidate_id,
            evidence: &ran.evidence,
            summary,
            passed,
            reason,
            diagnostics: json!({"gate":gate,"pbo":pbo,"engine":ran.diagnostics,
                "n":ledger.lifetime_trials,"n_eff":ledger.effective_trials}),
        },
    )?;
    answer["repeat"] = json!(false);
    Ok(answer)
}

/// A run that failed on infrastructure may run again; one the strategy broke
/// is final.
fn unscored_state(reason: &str) -> &'static str {
    let retryable = reason == "decision_preempted"
        || reason == "research_compute_busy"
        || reason.starts_with("archive_")
        || reason.contains("unavailable")
        || reason.contains("timeout");
    if retryable { "failed" } else { "invalid" }
}

struct ReportInput<'a> {
    candidate_id: i64,
    evidence: &'a Evidence,
    summary: Value,
    passed: bool,
    reason: &'a str,
    diagnostics: Value,
}

/// The Explore answer: the curve, its drawdowns and years, the gate and
/// whether a validation look may be requested now.
fn report(
    arenas: &ArenaStore,
    partition: &ActivePartition,
    input: &ReportInput<'_>,
) -> Result<Value> {
    let candidate_id = input.candidate_id;
    let e = input.evidence;
    let candidate = arenas.candidate(candidate_id)?.ok_or("candidate_unknown")?;
    let (mean, sd) = e.daily_mean_sd();
    let mut years = std::collections::BTreeMap::<i32, f64>::new();
    for (day, pnl) in &e.daily {
        *years.entry(chrono::Datelike::year(day)).or_default() += pnl.to_f64();
    }
    let worst = e.daily.iter().min_by_key(|d| d.1);
    let best = e.daily.iter().max_by_key(|d| d.1);
    let looked = arenas.look(partition.id, candidate_id)?.is_some();
    Ok(json!({
        "candidate_id":candidate_id,
        "arena":candidate.arena,
        "partition":{"id":partition.id,"version":partition.version,"explore":partition.spec.explore,
            "looks_used":partition.looks_used,"look_budget":partition.look_budget},
        "verdict":if input.passed {"pass"} else {"reject"},
        "reason":input.reason,
        "family":candidate.family,
        "curve":{"days":e.daily.len(),"mean_daily_net":mean,"sd_daily_net":sd,"sharpe":e.sharpe(),
            "best_day":best,"worst_day":worst,"active_sessions":e.active_sessions,"trades":e.trades},
        "yearly_net":years,
        "max_drawdown_bps":e.max_drawdown_bps,
        "scenarios":e.scenarios,
        "summary":input.summary,
        "diagnostics":input.diagnostics,
        "can_request_validation":input.passed && !looked && partition.looks_used < partition.look_budget,
        "evidence_only":true,"execution_authorized":false,
    }))
}

// ---------------------------------------------------------------- validate

/// The 1-bit answer a validation request returns to the model.
pub(crate) fn one_bit(passed: Option<bool>, reason: &str) -> Value {
    json!({"passed":passed,"reason":reason})
}

/// Ask for a validation look. Every refusal before the reservation costs no
/// look. An accepted request is queued, then run on the host at once; a run
/// that cannot finish now stays queued for the coordinator.
pub(crate) fn request_validation(
    x: &Ctx<'_>,
    store: &mut Store,
    arenas: &mut ArenaStore,
    generation: i64,
    night: NaiveDate,
    candidate_id: i64,
) -> Result<Value> {
    let Some(candidate) = arenas.candidate(candidate_id)? else {
        return Ok(one_bit(Some(false), "candidate_unknown"));
    };
    let Some(partition) = arenas.active_partition(candidate.arena)? else {
        return Ok(one_bit(Some(false), "partition_missing"));
    };
    if !x.settings.arena(candidate.arena).enabled {
        return Ok(one_bit(Some(false), "arena_disabled"));
    }
    let engine = x.runner.engine_sha256(candidate.arena);
    let passed_explore = arenas
        .evaluation(candidate_id, partition.id, Tier::Explore)?
        .is_some_and(|e| {
            e.state == "scored" && e.verdict.as_deref() == Some("pass") && e.engine_sha256 == engine
        });
    if !passed_explore {
        return Ok(one_bit(Some(false), "explore_not_passed"));
    }
    if arenas.look(partition.id, candidate_id)?.is_some() {
        return Ok(one_bit(Some(false), "look_already_used"));
    }
    if candidate.arena.slot().is_some()
        && !partition
            .spec
            .validate
            .iter()
            .any(|r| partition.spec.historical_challenge(*r))
    {
        return Ok(one_bit(Some(false), "options_challenge_unpinned"));
    }
    let key = EvaluationKey {
        candidate_id,
        partition_id: partition.id,
        engine_sha256: &engine,
        lease_generation: generation,
    };
    let gates = x.settings.gates_for(candidate.arena);
    let grant = match arenas.authorize_validate(key, &gates, x.now) {
        Ok(grant) => grant,
        Err(error) => return Ok(one_bit(Some(false), error.0)),
    };
    if let Err(error) = arenas.reserve_evaluation(&grant, x.now) {
        return Ok(one_bit(Some(false), error.0));
    }
    event(
        arenas,
        ResearchEvent {
            night_id: Some(night),
            arena: Some(candidate.arena),
            entity_kind: "candidate",
            entity_id: &candidate_id.to_string(),
            event_kind: "validation_queued",
            reason: None,
            body: None,
            at_ms: x.now,
        },
    );
    Ok(
        match run_validation(x, store, arenas, &grant, &candidate, &partition, night)? {
            Some(result) => one_bit(Some(result.passed), result.reason),
            None => one_bit(None, "validation_queued"),
        },
    )
}

/// Run a reserved validation under its grant: score it, spend the look and
/// promote a pass. `None` leaves it queued after an infrastructure failure.
fn run_validation(
    x: &Ctx<'_>,
    store: &mut Store,
    arenas: &mut ArenaStore,
    grant: &TierGrant<'_>,
    candidate: &CandidateRow,
    partition: &ActivePartition,
    night: NaiveDate,
) -> Result<Option<GateResult>> {
    let arena = candidate.arena;
    let s = x.settings.arena(arena);
    let gates = x.settings.gates_for(arena);
    let source = String::from_utf8(store.object(&candidate.source_sha256)?)
        .map_err(|_| "research_source_unreadable")?;
    let params: Value = serde_json::from_slice(&store.object(&candidate.params_sha256)?)?;
    let explore = arenas
        .evaluation(candidate.id, partition.id, Tier::Explore)?
        .ok_or("explore_not_passed")?;
    let explore = evidence_of(explore.evidence_blob.as_deref())?;
    arenas.record_exposure(grant, x.now)?;
    let run = x.runner.run(
        x.c,
        x.cfg,
        &Run {
            arena,
            tier: Tier::Validate,
            spec: &partition.spec,
            settings: &s,
            gates: &gates,
            source: &source,
            params: &params,
        },
        x.stop,
    );
    let (result, ran) = match run {
        Ok(ran) => {
            if arena.slot().is_some()
                && ran
                    .evidence
                    .scenario(SpreadScenario::HistoricalNormal)
                    .is_none()
            {
                arenas.invalidate_validation(grant, "options_challenge_missing", x.now)?;
                return Ok(Some(GateResult {
                    passed: false,
                    reason: "validation_run_invalid",
                    diagnostics: Value::Null,
                }));
            }
            let alpha = gates.alpha(partition.look_budget)?;
            (
                validate_gate(&ran.evidence, &explore, None, alpha, &gates),
                Some(ran),
            )
        }
        Err(error) => {
            let reason = crate::runtime::harness::failure_reason(error.as_ref());
            if unscored_state(&reason) == "failed" {
                return Ok(None);
            }
            arenas.invalidate_validation(grant, &reason, x.now)?;
            (
                GateResult {
                    passed: false,
                    reason: "validation_run_invalid",
                    diagnostics: json!({"error":reason}),
                },
                None,
            )
        }
    };
    if let Some(ran) = &ran {
        let body = blob(store, ran)?;
        arenas.score_evaluation(
            grant,
            &Score {
                net_pnl: ran
                    .evidence
                    .scenario(SpreadScenario::Normal)
                    .map_or(Amount::ZERO, |s| s.net_pnl),
                sharpe: ran.evidence.sharpe(),
                max_drawdown_bps: ran.evidence.max_drawdown_bps,
                trades: ran.evidence.trades,
                evidence_blob: &body.to_string(),
                result: &result,
            },
            x.now,
        )?;
    }
    event(
        arenas,
        ResearchEvent {
            night_id: Some(night),
            arena: Some(arena),
            entity_kind: "candidate",
            entity_id: &candidate.id.to_string(),
            event_kind: "validation_looked",
            reason: Some(result.reason),
            body: Some(&result.diagnostics),
            at_ms: x.now,
        },
    );
    if let Some(ran) = ran.filter(|_| result.passed) {
        promote(x, store, arenas, candidate, &ran.evidence, night)?;
    }
    Ok(Some(result))
}

/// Start a validated candidate's forward test when its arena has room and
/// its family holds fewer than two live champions, then register it.
fn promote(
    x: &Ctx<'_>,
    store: &mut Store,
    arenas: &mut ArenaStore,
    candidate: &CandidateRow,
    validated: &Evidence,
    night: NaiveDate,
) -> Result<()> {
    let arena = candidate.arena;
    let capacity = x.settings.arena(arena).forward_capacity;
    let refusal = if arenas.forward_capacity_count(arena)? >= capacity {
        Some("forward_capacity_full")
    } else if let Some(family) = arenas.candidate(candidate.id)?.and_then(|c| c.family)
        && arenas.live_family_champions(arena, family)? >= 2
    {
        Some("family_champion_limit")
    } else {
        None
    };
    if let Some(reason) = refusal {
        event(
            arenas,
            ResearchEvent {
                night_id: Some(night),
                arena: Some(arena),
                entity_kind: "candidate",
                entity_id: &candidate.id.to_string(),
                event_kind: "promotion_refused",
                reason: Some(reason),
                body: None,
                at_ms: x.now,
            },
        );
        return Ok(());
    }
    let params: Value = serde_json::from_slice(&store.object(&candidate.params_sha256)?)?;
    let strategy_id =
        crate::runtime::strategy_library::strategy_id(&candidate.source_sha256, &params)?;
    let (mean, sd) = validated.daily_mean_sd();
    arenas.upsert_promotion(&Promotion {
        candidate_id: candidate.id,
        arena,
        strategy_id,
        state: PromotionState::Forward,
        reason: "validated".into(),
        expected_daily_net: amount(mean)?,
        expected_sd: amount(sd.max(0.))?,
        since_ms: x.now,
        updated_ms: x.now,
    })?;
    event(
        arenas,
        ResearchEvent {
            night_id: Some(night),
            arena: Some(arena),
            entity_kind: "candidate",
            entity_id: &candidate.id.to_string(),
            event_kind: "promoted_forward",
            reason: None,
            body: None,
            at_ms: x.now,
        },
    );
    super::promotion::flush_library(x.c, x.cfg, store, arenas, x.now)?;
    Ok(())
}

/// Recover what an earlier lease holder left: an explore evaluation it never
/// finished fails (and may run again without a new trial), and a queued
/// validation passes to the current holder.
pub(crate) fn recover(arenas: &mut ArenaStore, generation: i64, now: i64) -> Result<usize> {
    let mut recovered = 0;
    for e in arenas.unfinished_evaluations(generation)? {
        match e.tier {
            Tier::Explore => {
                arenas.finish_unscored(e.id, generation, "failed", "evaluation_abandoned", now)?
            }
            Tier::Validate => arenas.adopt_validation(e.id, generation, now)?,
        }
        recovered += 1;
    }
    Ok(recovered)
}

/// A temporarily unavailable arena must not strand later reservations.
pub(crate) fn drain_validations(
    x: &Ctx<'_>,
    store: &mut Store,
    arenas: &mut ArenaStore,
    generation: i64,
    night: NaiveDate,
) -> Result<usize> {
    let mut ran = 0;
    let mut waiting = std::collections::BTreeSet::new();
    for queued in arenas.queued_validations()? {
        if (x.stop)() {
            break;
        }
        let Some(candidate) = arenas.candidate(queued.candidate_id)? else {
            continue;
        };
        if waiting.contains(&candidate.arena) {
            continue;
        }
        let Some(partition) = arenas
            .active_partition(candidate.arena)?
            .filter(|p| p.id == queued.partition_id)
        else {
            // Its partition rolled: the reservation never became a look.
            arenas.finish_unscored(queued.id, generation, "invalid", "partition_rolled", x.now)?;
            continue;
        };
        let settings = x.settings.arena(candidate.arena);
        let frozen_to = partition.spec.validate[0].to;
        if !settings.enabled
            || queued.engine_sha256 != x.runner.engine_sha256(candidate.arena)
            || !partition_spec(x.c, x.settings, candidate.arena, frozen_to)
                .is_ok_and(|spec| spec.canonical_sha256() == partition.spec.canonical_sha256())
        {
            arenas.finish_unscored(
                queued.id,
                generation,
                "invalid",
                "validation_terms_changed",
                x.now,
            )?;
            continue;
        }
        let key = EvaluationKey {
            candidate_id: candidate.id,
            partition_id: partition.id,
            engine_sha256: &queued.engine_sha256,
            lease_generation: generation,
        };
        let gates = x.settings.gates_for(candidate.arena);
        let grant = match arenas.authorize_validate(key, &gates, x.now) {
            Ok(grant) => grant,
            Err(error) => {
                arenas.finish_unscored(queued.id, generation, "invalid", error.0, x.now)?;
                continue;
            }
        };
        match run_validation(x, store, arenas, &grant, &candidate, &partition, night)? {
            Some(_) => ran += 1,
            None => {
                waiting.insert(candidate.arena);
            }
        }
    }
    Ok(ran)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::autoresearch::runner::{ArenaRunner, Ran, Run};
    use crate::runtime::autoresearch::{self, AutoGrant, TurnKind, execute_with, parse_tool};
    use crate::runtime::e2e_tests;
    use crate::runtime::planner::PlannerConfig;
    use chrono::Datelike;
    use nivra_core::book::SleeveId;
    use nivra_core::research::{ArenaQuota, Evidence, ResearchMove, ResearchNight, ScenarioScore};
    use nivra_store::research_v3::{ArenaIdea, ResearchDay};

    fn date(text: &str) -> NaiveDate {
        text.parse().unwrap()
    }
    fn ist(day: &str, hour: u32, minute: u32) -> i64 {
        chrono::DateTime::parse_from_rfc3339(&format!("{day}T{hour:02}:{minute:02}:00+05:30"))
            .unwrap()
            .timestamp_millis()
    }

    /// Weekday P&L series like the e2e fake runner, with three explores folds.
    fn test_evidence(from: NaiveDate, days: usize, base: i64, pattern: i64) -> Evidence {
        let mut daily = Vec::new();
        let mut day = from;
        let mut i = 0i64;
        while daily.len() < days {
            if !matches!(day.weekday(), chrono::Weekday::Sat | chrono::Weekday::Sun) {
                let wobble = ((i * (7 + 6 * pattern)) % (11 + 2 * pattern)) - (5 + pattern);
                daily.push((day, Amount::from_integer(base + wobble * 4)));
                i += 1;
            }
            day = day.succ_opt().unwrap();
        }
        let third = daily.len() / 3;
        let folds = (0..3)
            .map(|f| {
                let rows =
                    daily[f * third..if f == 2 { daily.len() } else { (f + 1) * third }].to_vec();
                Fold {
                    qualification_net_pnl: Some(
                        rows.iter()
                            .try_fold(Amount::ZERO, |s, r| s.checked_add(r.1))
                            .unwrap(),
                    ),
                    max_drawdown_bps: 50,
                    closed_trades: rows.len() as u64,
                    open_positions: 0,
                    daily_net_pnl: rows,
                }
            })
            .collect();
        let net = daily
            .iter()
            .try_fold(Amount::ZERO, |s, r| s.checked_add(r.1))
            .unwrap();
        let score = |net| ScenarioScore {
            net_pnl: net,
            max_drawdown_bps: 50,
            trades: days as u64,
            active_sessions: days as u32,
            failures: 0,
        };
        Evidence {
            trades: days as u64,
            active_sessions: days as u32,
            max_drawdown_bps: 50,
            failures: 0,
            open_positions: 0,
            capital: Amount::from_integer(100_000),
            scenarios: vec![
                (SpreadScenario::Normal, score(net)),
                (
                    SpreadScenario::Double,
                    score(net.checked_sub(Amount::from_integer(1)).unwrap()),
                ),
            ],
            daily,
            folds,
        }
    }

    struct Fake;
    impl ArenaRunner for Fake {
        fn engine_sha256(&self, _: ArenaId) -> String {
            nivra_core::hash::sha256_hex(b"fake-engine")
        }
        fn run(
            &self,
            _: &Config,
            _: &PlannerConfig,
            run: &Run<'_>,
            _: &dyn Fn() -> bool,
        ) -> Result<Ran> {
            let base = run.params["base"].as_i64().unwrap_or(40);
            let pattern = run.params["pattern"].as_i64().unwrap_or(0);
            let (from, days) = match run.tier {
                Tier::Explore => (run.spec.explore.from, 120),
                Tier::Validate => (run.spec.validate[0].from, 60),
            };
            let mut evidence = test_evidence(from, days, base, pattern);
            if run.tier == Tier::Validate && run.arena.slot().is_some() {
                for (current, historical) in [
                    (SpreadScenario::Normal, SpreadScenario::HistoricalNormal),
                    (SpreadScenario::Double, SpreadScenario::HistoricalDouble),
                ] {
                    evidence
                        .scenarios
                        .push((historical, evidence.scenario(current).unwrap().clone()));
                }
            }
            Ok(Ran {
                diagnostics: json!({"fake": true}),
                report: Some(serde_json::to_vec(&json!({"fake_report": base}))?),
                summary: json!({"normal_spread": {
                    "entry_rejections": {"no_signal": 3},
                    "exits": {"time": 2},
                    "fees": "4",
                    "gross_pnl": "100",
                    "worst_drawdown": {"peak_session": "2026-11-02",
                        "trough_session": "2026-11-03", "drawdown_bps": 50},
                    "yearly": [{"year": 2026, "net_pnl": "96", "max_drawdown_bps": 50}],
                    "strategy_failures": {"bad_action": 1}
                }}),
                evidence,
            })
        }
    }

    fn settings(extra: Value) -> AutoresearchSettings {
        let mut value = json!({
            "enabled": true,
            "skill_review": false,
            "gates": {"min_dsr": 0.0},
            "forward": {"swing_sessions": 3, "intraday_sessions": 3, "options_sessions": 3,
                "min_check_sessions": 1, "min_trades": 1},
            "arenas": {"options:open": {"look_budget": 5}},
        });
        for (key, item) in extra.as_object().unwrap() {
            value[key] = item.clone();
        }
        value["arenas"]["options:open"]["release_refs"] =
            json!([{"name": "nifty_options_minute_2017", "manifest_sha256": "a".repeat(64)}]);
        serde_json::from_value(value).unwrap()
    }

    fn planner(dir: &std::path::Path, settings: AutoresearchSettings) -> PlannerConfig {
        PlannerConfig {
            autoresearch: Some(settings),
            workspace: Some(serde_json::from_value(json!({"enabled": true})).unwrap()),
            research_tools: Some(
                serde_json::from_value(json!({
                    "queue": dir.join("jobs.sqlite"),
                    "stage_root": dir.join("stage"),
                    "registrations": [],
                }))
                .unwrap(),
            ),
            ..Default::default()
        }
    }

    fn script(c: &Config, cfg: &PlannerConfig) -> String {
        let root = crate::runtime::workspace::ensure(
            &crate::runtime::workspace::WorkspaceRoot::research(c, cfg).unwrap(),
            cfg.workspace.as_ref().unwrap(),
        )
        .unwrap();
        std::fs::create_dir_all(root.join("scratch")).unwrap();
        std::fs::write(root.join("scratch/probe.luau"), "return {}\n").unwrap();
        "scratch/probe.luau".into()
    }

    fn night(c: &Config, cfg: &PlannerConfig, sealed: NaiveDate, now: i64) -> AutoGrant {
        let settings = autoresearch::enabled(cfg).unwrap();
        let lease = autoresearch::open(c)
            .unwrap()
            .acquire_lease("coordinator", "test", 1, now, 86_400_000, &|_| true)
            .unwrap()
            .unwrap();
        let mut arenas = autoresearch::open_arena(c).unwrap();
        let x = Ctx {
            c,
            cfg,
            settings,
            runner: &Fake,
            now,
            stop: &|| false,
        };
        assert!(
            ensure_partitions(&x, &mut arenas, sealed, sealed)
                .unwrap()
                .is_empty()
        );
        let night = ResearchNight::at(now, 1230, 510, |_| true).unwrap();
        arenas
            .upsert_day(&ResearchDay {
                night,
                quotas: [ArenaQuota {
                    explore: 10,
                    compute_ms: 1,
                }; 5],
                plan_state: Some("written".into()),
                plan_blob: None,
                replans: 0,
                stop_reason: None,
                counters: json!({}),
                updated_ms: now,
            })
            .unwrap();
        AutoGrant {
            generation: lease.generation,
            kind: TurnKind::Goal,
            night: night.night_id,
        }
    }

    fn call(
        c: &Config,
        cfg: &PlannerConfig,
        grant: AutoGrant,
        name: &str,
        args: Value,
        now: i64,
    ) -> Result<Value> {
        execute_with(
            &Fake,
            c,
            cfg,
            Some(grant),
            parse_tool(name, args)?,
            now,
            &|| false,
        )
    }

    /// Cosmetic edits producing identical trades are repeats, ideas stop at
    /// `max_variants`, and goal status reports PBO-closed families.
    #[test]
    fn behavior_duplicates_idea_variants_and_goal_closed_families() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut c = e2e_tests::config(dir.path());
        c.sleeves = e2e_tests::test_sleeves("5000", "100000");
        let sealed = date("2026-12-11");
        c.session = sealed;
        let cfg = planner(dir.path(), settings(json!({})));
        let now = ist("2026-12-11", 22, 0);
        let g = night(&c, &cfg, sealed, now);
        let path = script(&c, &cfg);
        let idea_id = {
            let arenas = autoresearch::open_arena(&c)?;
            arenas.create_idea(&ArenaIdea {
                night_id: Some(g.night),
                arena: ArenaId::OptionsOpen,
                path: None,
                family_hint: None,
                move_kind: ResearchMove::NewFamily,
                hypothesis: "Probe drift.".into(),
                falsifier: "No edge after costs.".into(),
                parent_candidate: None,
                grid: None,
                max_variants: Some(2),
                status: IdeaStatus::Open,
                note: None,
                created_ms: now,
                updated_ms: now,
            })?
        };
        let evaluate = |params: Value, at: i64| {
            call(
                &c,
                &cfg,
                g,
                "evaluate",
                json!({"arena": "options:open", "source_path": &path,
                    "params": params.to_string(), "parent_candidate": null,
                    "idea_id": idea_id}),
                at,
            )
        };
        let first = evaluate(json!({"base": 40, "pattern": 0}), now)?;
        assert_eq!(first["verdict"], "pass", "{first}");
        let candidate = first["candidate_id"].as_i64().unwrap();
        assert_eq!(first["summary"]["entry_rejections"]["no_signal"], 3);
        assert_eq!(first["summary"]["first_failure"]["code"], "bad_action");
        assert_eq!(
            first["summary"]["worst_drawdown"]["trough_session"],
            "2026-11-03"
        );
        assert_eq!(first["summary"]["fees"], "4");
        assert_eq!(first["summary"]["failures"], 0);

        let cosmetic = evaluate(
            json!({"base": 40, "pattern": 0, "cosmetic_note": "no-op edit"}),
            now + 1,
        )?;
        assert_eq!(cosmetic["repeat"], true, "{cosmetic}");
        assert_eq!(cosmetic["duplicate_of_candidate"], candidate);
        assert_eq!(cosmetic["candidate_id"], candidate);
        let rollup = autoresearch::open_arena(&c)?;
        assert_eq!(rollup.arena_ledger(ArenaId::OptionsOpen)?.0, 1);
        assert_eq!(
            rollup
                .scored(
                    rollup.active_partition(ArenaId::OptionsOpen)?.unwrap().id,
                    Tier::Explore
                )?
                .len(),
            1
        );
        assert_eq!(
            rollup.day(g.night)?.unwrap().counters["explore"]["options:open"],
            1
        );
        drop(rollup);

        let third = evaluate(json!({"base": 41, "pattern": 1}), now + 2)?;
        assert_eq!(third["verdict"], "pass", "{third}");
        assert_ne!(third["candidate_id"], candidate);
        let fourth = evaluate(json!({"base": 42, "pattern": 2}), now + 3);
        assert_eq!(fourth.unwrap_err().to_string(), "idea_variants_spent");
        let repeat = evaluate(json!({"base": 40, "pattern": 0}), now + 4)?;
        assert_eq!(
            (repeat["repeat"].clone(), repeat["candidate_id"].as_i64()),
            (json!(true), Some(candidate))
        );
        let mut arenas = autoresearch::open_arena(&c)?;
        assert_eq!(arenas.arena_ledger(ArenaId::OptionsOpen)?.0, 2);
        assert_eq!(arenas.idea_variants_used(idea_id)?, 2);

        // Seed a PBO-closed family on the active partition and read it through
        // goal_status.
        let partition = arenas.active_partition(ArenaId::OptionsOpen)?.unwrap();
        let engine = Fake.engine_sha256(ArenaId::OptionsOpen);
        let closed_id = arenas.freeze_candidate(&Candidate {
            arena: ArenaId::OptionsOpen,
            source_path: "scratch/closed.luau",
            source_sha256: "closed-source-sha",
            params_sha256: "closed-params-sha",
            parent_id: None,
            idea_id: None,
            family_hint: None,
            frozen_ms: now,
        })?;
        let key = EvaluationKey {
            candidate_id: closed_id,
            partition_id: partition.id,
            engine_sha256: &engine,
            lease_generation: g.generation,
        };
        let grant = TierGrant::explore(key);
        arenas.reserve_evaluation(&grant, now + 5)?;
        let closed_gate = GateResult {
            passed: false,
            reason: "family_closed_pbo",
            diagnostics: json!({"pbo": 0.6}),
        };
        arenas.score_evaluation(
            &grant,
            &Score {
                net_pnl: Amount::from_integer(1),
                sharpe: Some(0.1),
                max_drawdown_bps: 10,
                trades: 10,
                evidence_blob: "{}",
                result: &closed_gate,
            },
            now + 5,
        )?;
        let scored = arenas.scored(partition.id, Tier::Explore)?;
        let series: Vec<_> = scored
            .iter()
            .enumerate()
            .map(|(index, row)| {
                (
                    row.candidate_id,
                    vec![(date("2025-01-02") + chrono::Days::new(index as u64), 1.0)],
                )
            })
            .collect();
        arenas.cluster_ledger(key, &series, now + 5)?;
        let status = call(&c, &cfg, g, "goal_status", json!({}), now + 6)?;
        let closed = status["closed_families"].as_array().unwrap();
        assert!(
            closed.iter().any(|family| {
                family["arena"] == "options:open"
                    && family["family"] == closed_id
                    && family["reason"] == "family_closed_pbo"
            }),
            "{status}"
        );
        Ok(())
    }

    /// Reading 200 stored evidence blobs for clustering costs only the daily
    /// curve, and matches the full `Evidence::daily_returns` projection.
    #[test]
    fn lightweight_blob_projection_matches_full_evidence_over_200_evaluations() -> Result<()> {
        let start = date("2024-01-01");
        let daily: Vec<_> = (0..120u64)
            .map(|index| {
                (
                    start + chrono::Days::new(index),
                    Amount::from_integer(index as i64 % 7 - 3),
                )
            })
            .collect();
        let fold = Fold {
            qualification_net_pnl: Some(Amount::from_integer(1)),
            max_drawdown_bps: 5,
            closed_trades: 120,
            open_positions: 0,
            daily_net_pnl: daily.clone(),
        };
        let scenario = ScenarioScore {
            net_pnl: Amount::from_integer(10),
            max_drawdown_bps: 5,
            trades: 120,
            active_sessions: 120,
            failures: 0,
        };
        let evidence = Evidence {
            daily,
            folds: vec![fold.clone(), fold.clone(), fold],
            trades: 120,
            active_sessions: 120,
            max_drawdown_bps: 5,
            failures: 0,
            open_positions: 0,
            capital: Amount::from_integer(250_000),
            scenarios: vec![
                (SpreadScenario::Normal, scenario.clone()),
                (SpreadScenario::Double, scenario),
            ],
        };
        let blob = serde_json::to_string(&json!({
            "evidence": evidence,
            "diagnostics": {"pad": "x".repeat(16_384)},
            "summary": {"normal_spread": {"entry_rejections": {"no_signal": 1},
                "pad": "y".repeat(16_384)}},
        }))?;
        let expected = evidence_of(Some(&blob))?.daily_returns();
        for _ in 0..200 {
            assert_eq!(stored_daily_returns(Some(&blob))?, expected);
        }
        // Keep the options sleeve import used by the shared test helpers.
        assert_eq!(ArenaId::OptionsOpen.sleeve(), SleeveId::Options);
        Ok(())
    }
}
