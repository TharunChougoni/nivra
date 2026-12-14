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
    ActivePartition, ArenaStore, Candidate, CandidateRow, EvaluationKey, IdeaStatus, Promotion,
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
    let engine = x.runner.engine_sha256(a.arena);
    if let Some(done) = arenas.evaluation(candidate_id, partition.id, Tier::Explore)?
        && done.engine_sha256 == engine
    {
        match done.state.as_str() {
            "scored" => {
                let evidence = evidence_of(done.evidence_blob.as_deref())?;
                let mut answer = report(
                    arenas,
                    &partition,
                    candidate_id,
                    &evidence,
                    done.verdict.as_deref() == Some("pass"),
                    done.reason.as_deref().unwrap_or(""),
                    Value::Null,
                )?;
                answer["repeat"] = json!(true);
                return Ok(answer);
            }
            "invalid" => {
                return Err(done
                    .reason
                    .unwrap_or_else(|| "evaluation_invalid".into())
                    .into());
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
    let mut series = Vec::new();
    let mut sharpes = Vec::new();
    for other in &others {
        let evidence = evidence_of(other.evidence_blob.as_deref())?;
        series.push((other.candidate_id, evidence.daily_returns()));
        sharpes.extend(other.sharpe);
    }
    series.push((candidate_id, ran.evidence.daily_returns()));
    sharpes.extend(ran.evidence.sharpe());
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
    let mut result = explore_gate(&ran.evidence, parent_evidence.as_ref(), &ledger, &gates);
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
        result = GateResult {
            passed: false,
            reason: "family_closed_pbo",
            diagnostics: json!({"pbo":pbo}),
        };
    }
    let body = blob(store, &ran)?;
    let normal = ran.evidence.scenario(SpreadScenario::Normal);
    arenas.score_evaluation(
        &grant,
        &Score {
            net_pnl: normal.map_or(Amount::ZERO, |s| s.net_pnl),
            sharpe: ran.evidence.sharpe(),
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
            reason: Some(result.reason),
            body: None,
            at_ms: x.now,
        },
    );
    let mut answer = report(
        arenas,
        &partition,
        candidate_id,
        &ran.evidence,
        result.passed,
        result.reason,
        json!({"gate":result.diagnostics,"pbo":pbo,"engine":ran.diagnostics,
            "n":ledger.lifetime_trials,"n_eff":ledger.effective_trials}),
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

/// The Explore answer: the curve, its drawdowns and years, the gate and
/// whether a validation look may be requested now.
fn report(
    arenas: &ArenaStore,
    partition: &ActivePartition,
    candidate_id: i64,
    e: &Evidence,
    passed: bool,
    reason: &str,
    diagnostics: Value,
) -> Result<Value> {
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
        "verdict":if passed {"pass"} else {"reject"},
        "reason":reason,
        "family":candidate.family,
        "curve":{"days":e.daily.len(),"mean_daily_net":mean,"sd_daily_net":sd,"sharpe":e.sharpe(),
            "best_day":best,"worst_day":worst,"active_sessions":e.active_sessions,"trades":e.trades},
        "yearly_net":years,
        "max_drawdown_bps":e.max_drawdown_bps,
        "scenarios":e.scenarios,
        "diagnostics":diagnostics,
        "can_request_validation":passed && !looked && partition.looks_used < partition.look_budget,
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
