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
use nivra_store::research_memory::Store;
use nivra_store::research_v3::{
    ActivePartition, ArenaStore, Candidate, CandidateRow, EvaluationKey, EvaluationRow, Promotion,
    ResearchEvent, Score, TierGrant,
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
        gate_version: 2,
    };
    spec.validate()?;
    Ok(spec)
}

/// Whether the active partition must roll, and why: its frozen terms changed,
/// its looks are spent with newer sealed data, or `roll_months` of new sealed
/// data accrued. Checking `terms_changed` first ensures a `looks_spent` arena
/// on a static release can always roll when the operator raises `look_budget`
/// or updates releases/costs/gates.
fn roll_reason(
    active: &ActivePartition,
    want: &PartitionSpec,
    roll_months: u32,
) -> Option<&'static str> {
    let recent_to = active.spec.validate.iter().map(|r| r.to).max()?;
    let spec = &active.spec;
    if spec.explore.from != want.explore.from
        || spec.look_budget != want.look_budget
        || spec.costs_sha256 != want.costs_sha256
        || spec.release_refs != want.release_refs
        || spec.gate_version != want.gate_version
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
    } else if active.looks_used >= active.look_budget {
        (want.validate[0].to > recent_to).then_some("looks_spent")
    } else if recent_to
        .checked_add_months(Months::new(roll_months))
        .is_some_and(|due| want.validate[0].to >= due)
    {
        Some("new_data")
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
    pub params: Value,
    #[serde(default)]
    pub parent_candidate: Option<i64>,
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
        "calls",
        "superseded_exits",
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
            "calls",
            "superseded_exits",
            "buy_signals",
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

/// Return the original score and recheck the current validation allowance.
fn repeat_report(
    x: &Ctx<'_>,
    arenas: &ArenaStore,
    partition: &ActivePartition,
    key: EvaluationKey<'_>,
    scored: &EvaluationRow,
) -> Result<Value> {
    let (evidence, summary) = evidence_and_summary_of(scored.evidence_blob.as_deref())?;
    let compact = compact_summary(&summary, evidence.failures);
    let mut answer = report(
        x,
        arenas,
        partition,
        &ReportInput {
            key: EvaluationKey {
                candidate_id: scored.candidate_id,
                ..key
            },
            evidence: &evidence,
            summary: compact,
            passed: scored.verdict.as_deref() == Some("pass"),
            reason: scored.reason.as_deref().unwrap_or(""),
            diagnostics: Value::Null,
        },
    )?;
    answer["repeat"] = json!(true);
    if scored.candidate_id != key.candidate_id {
        answer["duplicate_of_candidate"] = json!(scored.candidate_id);
    }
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
    if !a.params.is_object() {
        return Err("research_params_invalid".into());
    }
    let engine = x.runner.engine_sha256(a.arena);
    // A missing parent would make paired folds compare against zero. Refuse
    // before freezing lineage, reserving a variant or running the evaluator.
    let parent_evidence = match a.parent_candidate {
        Some(parent) => {
            let score = arenas
                .evaluation(parent, partition.id, Tier::Explore)?
                .filter(|e| e.state == "scored" && e.engine_sha256 == engine)
                .ok_or("research_parent_unavailable")?;
            Some(evidence_of(score.evidence_blob.as_deref())?)
        }
        None => None,
    };
    let params = &a.params;
    let source = super::read_script(x.c, x.cfg, &a.source_path)?;
    let source_sha256 = store.put_object(source.as_bytes())?;
    let params_sha256 = store.put_object(&canonical(params)?)?;
    let candidate_id = arenas
        .freeze_candidate(&Candidate {
            arena: a.arena,
            source_path: &a.source_path,
            source_sha256: &source_sha256,
            params_sha256: &params_sha256,
            parent_id: a.parent_candidate,
            idea_id: None,
            family_hint: None,
            frozen_ms: x.now,
        })
        .map_err(|_| "research_candidate_freeze_failed")?;
    if arenas
        .candidate(candidate_id)?
        .ok_or("candidate_unknown")?
        .parent_id
        != a.parent_candidate
    {
        return Err("research_parent_mismatch".into());
    }
    let key = EvaluationKey {
        candidate_id,
        partition_id: partition.id,
        engine_sha256: &engine,
        lease_generation: generation,
    };
    if let Some(done) = arenas.evaluation(candidate_id, partition.id, Tier::Explore)?
        && done.engine_sha256 == engine
    {
        match done.state.as_str() {
            "scored" => return repeat_report(x, arenas, &partition, key, &done),
            "invalid" => {
                if let Some(dup_id) = done.reason.as_deref().and_then(duplicate_target)
                    && let Some(duplicate) = arenas
                        .evaluation(dup_id, partition.id, Tier::Explore)?
                        .filter(|e| e.state == "scored" && e.engine_sha256 == engine)
                {
                    return repeat_report(x, arenas, &partition, key, &duplicate);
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
    if let Err(reason) = store.reserve_variant(&key_text, night, &x.settings.day_limits(), x.now)? {
        return Err(reason.into());
    }
    let grant = TierGrant::explore(key);
    let evaluation = arenas.reserve_evaluation(&grant, x.now)?;
    count(arenas, night, &["explore", a.arena.as_str()], 1, x.now)?;
    let gates = x.settings.gates_for(a.arena);
    let mut ran = match x.runner.run(
        x.c,
        x.cfg,
        &Run {
            arena: a.arena,
            tier: Tier::Explore,
            spec: &partition.spec,
            settings: &s,
            gates: &gates,
            source: &source,
            params,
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
            count(arenas, night, &["explore", a.arena.as_str()], -1, x.now)?;
            return Err(reason.into());
        }
    };
    ran.evidence.param_count = params.as_object().map(|m| m.len() as u32);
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
        if other
            .reason
            .as_deref()
            .is_some_and(nivra_core::research::is_clean_gate_reason)
        {
            sharpes.extend(other.sharpe);
        }
    }
    if let Some(duplicate) = duplicate {
        arenas.discard_duplicate_evaluation(&grant, duplicate.candidate_id, x.now)?;
        count(arenas, night, &["explore", a.arena.as_str()], -1, x.now)?;
        return repeat_report(x, arenas, &partition, key, &duplicate);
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
    let mut result = explore_gate(
        &ran.evidence,
        parent_evidence.as_ref(),
        a.parent_candidate,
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
        x,
        arenas,
        &partition,
        &ReportInput {
            key,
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

/// Re-score an already frozen candidate on its arena's active partition as a
/// root baseline (used after a partition roll or gate recalibration so the
/// candidate goes through the genuine Explore gate before validation).
pub(crate) fn re_explore_candidate(
    x: &Ctx<'_>,
    store: &mut Store,
    arenas: &mut ArenaStore,
    generation: i64,
    night: NaiveDate,
    candidate_id: i64,
) -> Result<Value> {
    let candidate = arenas.candidate(candidate_id)?.ok_or("candidate_unknown")?;
    let arena = candidate.arena;
    let s = x.settings.arena(arena);
    if !s.enabled {
        return Err("arena_disabled".into());
    }
    let partition = arenas.active_partition(arena)?.ok_or("partition_missing")?;
    let engine = x.runner.engine_sha256(arena);
    let key = EvaluationKey {
        candidate_id,
        partition_id: partition.id,
        engine_sha256: &engine,
        lease_generation: generation,
    };
    if let Some(done) = arenas.evaluation(candidate_id, partition.id, Tier::Explore)?
        && done.engine_sha256 == engine
        && done.state == "scored"
    {
        return repeat_report(x, arenas, &partition, key, &done);
    }
    let source = String::from_utf8(store.object(&candidate.source_sha256)?)
        .map_err(|_| "research_source_unreadable")?;
    let params: Value = serde_json::from_slice(&store.object(&candidate.params_sha256)?)?;
    let grant = TierGrant::explore(key);
    let evaluation = arenas.reserve_evaluation(&grant, x.now)?;
    let gates = x.settings.gates_for(arena);
    let mut ran = match x.runner.run(
        x.c,
        x.cfg,
        &Run {
            arena,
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
    ran.evidence.param_count = params.as_object().map(|m| m.len() as u32);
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
    let mut series = Vec::with_capacity(others.len() + 1);
    let mut sharpes = Vec::new();
    for other in &others {
        let returns = stored_daily_returns(other.evidence_blob.as_deref())?;
        series.push((other.candidate_id, returns));
        if other
            .reason
            .as_deref()
            .is_some_and(nivra_core::research::is_clean_gate_reason)
        {
            sharpes.extend(other.sharpe);
        }
    }
    series.push((candidate_id, candidate_returns));
    sharpes.extend(candidate_sharpe);
    let groups = cluster_returns(&series, CORRELATION_THRESHOLD);
    let (lifetime, prior) = arenas.arena_ledger(arena)?;
    let ledger = Ledger::clustered(lifetime, prior, &groups, sharpes);
    let group = groups
        .iter()
        .find(|g| g.contains(&candidate_id))
        .cloned()
        .unwrap_or_default();
    let mut result = explore_gate(&ran.evidence, None, None, &ledger, &gates);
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
            arena: Some(arena),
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
        x,
        arenas,
        &partition,
        &ReportInput {
            key,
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
/// (including deterministic Luau sandbox timeouts) is final so repeated calls
/// fail fast without burning compute or quota.
fn unscored_state(reason: &str) -> &'static str {
    if reason.starts_with("archive_bars_strategy_")
        || reason.starts_with("minute_replay_strategy_")
        || reason.starts_with("option_backtest_strategy_")
    {
        return "invalid";
    }
    let retryable = reason == "decision_preempted"
        || reason == "research_compute_busy"
        || reason.starts_with("archive_")
        || reason.contains("unavailable")
        || reason.contains("timeout");
    if retryable { "failed" } else { "invalid" }
}

struct ReportInput<'a> {
    key: EvaluationKey<'a>,
    evidence: &'a Evidence,
    summary: Value,
    passed: bool,
    reason: &'a str,
    diagnostics: Value,
}

/// The Explore answer: the curve, its drawdowns and years, the gate and
/// whether a validation look may be requested now.
fn report(
    x: &Ctx<'_>,
    arenas: &ArenaStore,
    partition: &ActivePartition,
    input: &ReportInput<'_>,
) -> Result<Value> {
    let candidate_id = input.key.candidate_id;
    let e = input.evidence;
    let candidate = arenas.candidate(candidate_id)?.ok_or("candidate_unknown")?;
    let (mean, sd) = e.daily_mean_sd();
    let mut years = std::collections::BTreeMap::<i32, f64>::new();
    for (day, pnl) in &e.daily {
        *years.entry(chrono::Datelike::year(day)).or_default() += pnl.to_f64();
    }
    let worst = e.daily.iter().min_by_key(|d| d.1);
    let best = e.daily.iter().max_by_key(|d| d.1);
    let validation_blocked = if input.passed {
        validation_grant(x, arenas, partition, input.key)
            .err()
            .map(|e| e.0)
    } else {
        Some("explore_not_passed")
    };
    let parent = match candidate.parent_id {
        Some(id) => arenas
            .evaluation(id, partition.id, Tier::Explore)?
            .filter(|p| p.state == "scored")
            .map(|p| {
                json!({"trades":p.trades,"net_pnl":p.net_pnl,"sharpe":p.sharpe,
                "max_drawdown_bps":p.max_drawdown_bps,"verdict":p.verdict,"reason":p.reason})
            }),
        None => None,
    };
    Ok(json!({
        "candidate_id":candidate_id,
        "arena":candidate.arena,
        "parent_candidate":candidate.parent_id,"parent_comparison":parent,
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
        "can_request_validation":validation_blocked.is_none(),
        "validation_blocked":validation_blocked,
        "evidence_only":true,"execution_authorized":false,
    }))
}

// ---------------------------------------------------------------- validate

/// The 1-bit answer a validation request returns to the model.
pub(crate) fn one_bit(passed: Option<bool>, reason: &str) -> Value {
    json!({"passed":passed,"reason":reason})
}

/// Shared read-only check for Explore feedback and the actual request.
/// Reservation rechecks the budget inside the write transaction.
fn validation_grant<'a>(
    x: &Ctx<'_>,
    arenas: &ArenaStore,
    partition: &ActivePartition,
    key: EvaluationKey<'a>,
) -> nivra_store::research_memory::Result<TierGrant<'a>> {
    use nivra_store::research_memory::Error;
    if arenas.look(partition.id, key.candidate_id)?.is_some() {
        return Err(Error("look_already_used"));
    }
    let arena = partition.spec.arena;
    if arena.slot().is_some()
        && !partition
            .spec
            .validate
            .iter()
            .any(|r| partition.spec.historical_challenge(*r))
    {
        return Err(Error("options_challenge_unpinned"));
    }
    if arenas
        .evaluation(key.candidate_id, partition.id, Tier::Validate)?
        .is_some()
    {
        return Err(Error("validation_already_reserved"));
    }
    if let Some(cap) = x.settings.arena(arena).max_looks_per_night {
        let cutoff = x.now.saturating_sub(18 * 3_600_000);
        let recent = arenas
            .looks(partition.id)?
            .into_iter()
            .filter(|row| row.at_ms >= cutoff)
            .count();
        if recent >= cap as usize {
            return Err(Error("night_look_limit_reached"));
        }
    }
    arenas.authorize_validate(key, &x.settings.gates_for(arena), x.now)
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
    let key = EvaluationKey {
        candidate_id,
        partition_id: partition.id,
        engine_sha256: &engine,
        lease_generation: generation,
    };
    let grant = match validation_grant(x, arenas, &partition, key) {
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

/// Recover promotion for a candidate whose Validate evaluation already passed
/// on the active partition (e.g. if an earlier promotion step aborted after the
/// validation look committed). Idempotent when a promotion row already exists.
pub(crate) fn recover_promotion(
    x: &Ctx<'_>,
    store: &mut Store,
    arenas: &mut ArenaStore,
    candidate_id: i64,
    night: NaiveDate,
) -> Result<bool> {
    if arenas
        .promotions()?
        .iter()
        .any(|p| p.candidate_id == candidate_id)
    {
        return Ok(false);
    }
    let Some(candidate) = arenas.candidate(candidate_id)? else {
        return Ok(false);
    };
    let Some(partition) = arenas.active_partition(candidate.arena)? else {
        return Ok(false);
    };
    let Some(val) = arenas
        .evaluation(candidate_id, partition.id, Tier::Validate)?
        .filter(|e| e.state == "scored" && e.verdict.as_deref() == Some("pass"))
    else {
        return Ok(false);
    };
    let evidence = evidence_of(val.evidence_blob.as_deref())?;
    promote(x, store, arenas, &candidate, &evidence, night)?;
    Ok(arenas
        .promotions()?
        .iter()
        .any(|p| p.candidate_id == candidate_id))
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
    use nivra_core::research::{ArenaQuota, Evidence, ResearchNight, ScenarioScore};
    use nivra_store::research_v3::ResearchDay;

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
            param_count: None,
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
            if let Some(code) = run.params["fail_code"].as_str() {
                return Err(code.to_owned().into());
            }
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

    #[test]
    fn evaluate_variant_budget_stays_with_research_night_after_midnight() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut c = e2e_tests::config(dir.path());
        c.sleeves = e2e_tests::test_sleeves("5000", "100000");
        c.session = date("2026-12-11");
        let cfg = planner(dir.path(), settings(json!({"day": {"variants": 1}})));
        let before_midnight = ist("2026-12-11", 23, 59);
        let after_midnight = ist("2026-12-12", 0, 1);
        let grant = night(&c, &cfg, c.session, before_midnight);
        let path = script(&c, &cfg);
        let evaluate = |base, now| {
            call(
                &c,
                &cfg,
                grant,
                "evaluate",
                json!({"arena": "options:open", "source_path": &path,
                    "params": {"base": base}}),
                now,
            )
        };
        assert_eq!(evaluate(40, before_midnight)?["verdict"], "pass");
        assert_eq!(
            evaluate(41, after_midnight)
                .err()
                .map(|error| error.to_string())
                .as_deref(),
            Some("day_variants_exhausted")
        );
        Ok(())
    }

    #[test]
    fn evaluate_params_deduplicate_and_goal_reports_closed_families() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut c = e2e_tests::config(dir.path());
        c.sleeves = e2e_tests::test_sleeves("5000", "100000");
        let sealed = date("2026-12-11");
        c.session = sealed;
        let cfg = planner(dir.path(), settings(json!({})));
        let now = ist("2026-12-11", 22, 0);
        let g = night(&c, &cfg, sealed, now);
        let path = script(&c, &cfg);
        let evaluate = |params: Value, at: i64| {
            call(
                &c,
                &cfg,
                g,
                "evaluate",
                json!({"arena": "options:open", "source_path": &path,
                    "params": params}),
                at,
            )
        };
        for invalid in [json!("{\"base\":40}"), json!([40]), Value::Null] {
            assert_eq!(
                evaluate(invalid, now).unwrap_err().to_string(),
                "research_params_invalid"
            );
        }
        for (field, value, expected) in [
            ("idea_id", json!(1), "research_memory_args_invalid"),
            ("parent_candidate", json!(0), "research_memory_args_invalid"),
            (
                "parent_candidate",
                json!(999_999),
                "research_parent_unavailable",
            ),
        ] {
            let mut args = json!({"arena": "options:open", "source_path": &path,
                "params": {"base": 40}});
            args[field] = value;
            assert_eq!(
                call(&c, &cfg, g, "evaluate", args, now)
                    .unwrap_err()
                    .to_string(),
                expected
            );
        }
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

        let child = |parent| {
            call(
                &c,
                &cfg,
                g,
                "evaluate",
                json!({"arena":"options:open","source_path":&path,
            "params":{"base": 41,"pattern":1},"parent_candidate":parent}),
                now + 2,
            )
        };
        // A candidate with no comparable score must never become a zero baseline.
        let unscored = autoresearch::open_arena(&c)?.freeze_candidate(&Candidate {
            arena: ArenaId::OptionsOpen,
            source_path: "scratch/old.luau",
            source_sha256: "old-source",
            params_sha256: "old-params",
            parent_id: None,
            idea_id: None,
            family_hint: None,
            frozen_ms: now,
        })?;
        assert_eq!(
            child(unscored).unwrap_err().to_string(),
            "research_parent_unavailable"
        );
        assert_eq!(
            autoresearch::open_arena(&c)?
                .arena_ledger(ArenaId::OptionsOpen)?
                .0,
            1
        );
        let third = child(candidate)?;
        assert_eq!(third["parent_candidate"], candidate);
        assert_eq!(
            third["parent_comparison"]["trades"],
            first["curve"]["trades"]
        );
        assert_eq!(third["verdict"], "reject", "{third}");
        assert_eq!(third["reason"], "paired_folds_not_improved");
        assert_eq!(third["can_request_validation"], false);
        assert_ne!(third["candidate_id"], candidate);
        assert_eq!(
            evaluate(json!({"base":41,"pattern":1}), now + 3)
                .unwrap_err()
                .to_string(),
            "research_parent_mismatch"
        );
        let relabeled = call(
            &c,
            &cfg,
            g,
            "evaluate",
            json!({"arena":"options:open","source_path":&path,
                "params":{"base":40,"pattern":0,"cosmetic_note":"no-op edit"},
                "parent_candidate":candidate}),
            now + 3,
        );
        assert_eq!(
            relabeled.unwrap_err().to_string(),
            "research_parent_mismatch"
        );
        assert_eq!(child(candidate)?["repeat"], true);
        let repeat = evaluate(json!({"pattern": 0, "base": 40}), now + 4)?;
        assert_eq!(
            (repeat["repeat"].clone(), repeat["candidate_id"].as_i64()),
            (json!(true), Some(candidate))
        );
        let arenas = autoresearch::open_arena(&c)?;
        assert_eq!(arenas.arena_ledger(ArenaId::OptionsOpen)?.0, 2);
        drop(arenas);

        // Deterministic strategy timeouts are final ("invalid") and refund the
        // daily Explore quota; transient host errors stay retryable ("failed")
        // and also refund quota.
        assert_eq!(
            unscored_state("archive_bars_strategy_worker_timeout"),
            "invalid"
        );
        assert_eq!(unscored_state("archive_bars_wall_budget"), "failed");
        let before_timeout = autoresearch::open_arena(&c)?
            .day(g.night)?
            .unwrap()
            .counters["explore"]["options:open"]
            .as_i64()
            .unwrap_or(0);
        let timeout_err = evaluate(
            json!({"fail_code": "archive_bars_strategy_worker_timeout", "tag": "t1"}),
            now + 5,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(timeout_err, "archive_bars_strategy_worker_timeout");
        assert_eq!(
            autoresearch::open_arena(&c)?
                .day(g.night)?
                .unwrap()
                .counters["explore"]["options:open"]
                .as_i64()
                .unwrap_or(0),
            before_timeout,
            "timeout must refund quota"
        );
        // Resubmitting the identical timing-out candidate fails fast from its
        // recorded "invalid" state without consuming quota.
        let retry_err = evaluate(
            json!({"fail_code": "archive_bars_strategy_worker_timeout", "tag": "t1"}),
            now + 6,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(retry_err, "archive_bars_strategy_worker_timeout");
        assert_eq!(
            autoresearch::open_arena(&c)?
                .day(g.night)?
                .unwrap()
                .counters["explore"]["options:open"]
                .as_i64()
                .unwrap_or(0),
            before_timeout
        );
        let host_err = evaluate(
            json!({"fail_code": "archive_bars_wall_budget", "tag": "t2"}),
            now + 7,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(host_err, "archive_bars_wall_budget");
        assert_eq!(
            autoresearch::open_arena(&c)?
                .day(g.night)?
                .unwrap()
                .counters["explore"]["options:open"]
                .as_i64()
                .unwrap_or(0),
            before_timeout,
            "host failure must refund quota"
        );
        // Pre-clean rejected runs (e.g. negative-PnL scenario_failed) must stay
        // out of DSR's comparable_trials dispersion pool.
        let broken = evaluate(json!({"base": -40, "pattern": 2}), now + 8)?;
        assert_eq!(broken["reason"], "scenario_failed");
        let clean_next = evaluate(json!({"base": 55, "pattern": 3}), now + 9)?;
        let clean_comp = clean_next["diagnostics"]["gate"]["comparable_trials"]
            .as_u64()
            .unwrap();
        let mut arenas = autoresearch::open_arena(&c)?;
        let partition = arenas.active_partition(ArenaId::OptionsOpen)?.unwrap();
        let scored_total = arenas.scored(partition.id, Tier::Explore)?.len() as u64;
        assert!(
            clean_comp < scored_total,
            "scenario_failed trial must not enter comparable_trials ({clean_comp} vs {scored_total})"
        );

        // Seed a PBO-closed family on the active partition and read it through
        // goal_status.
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
            param_count: None,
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
        // Float strategy params must hash and promote cleanly without
        // triggering canonical_json_float_unsupported.
        let float_id = crate::runtime::strategy_library::strategy_id(
            &"a".repeat(64),
            &json!({"bear_scale": 0.5, "zero": -0.0}),
        )?;
        assert_eq!(float_id.len(), 64);
        assert_eq!(ArenaId::OptionsOpen.sleeve(), SleeveId::Options);
        Ok(())
    }
}
