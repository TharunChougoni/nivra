//! The single qualification authority: a validated candidate's `promotion`
//! row. The library registers it from the outbox, the nightly scoreboard's
//! rows feed its forward test, and the rungs the executor and desk read are
//! published from its state. Nothing here writes the desk's mailbox.
use super::arena::evidence_of;
use super::settings::AutoresearchSettings;
use crate::runtime::planner::PlannerConfig;
use crate::runtime::strategy_library::qualification::{PublishedRung, Rungs};
use crate::runtime::strategy_library::{self, Author, Library, acceptance, review};
use crate::runtime::{Config, Result};
use nivra_core::qualification::Rung;
use nivra_core::research::*;
use nivra_core::time::ist_date;
use nivra_store::research_memory::{NewFinding, Store};
use nivra_store::research_v3::{ArenaStore, Promotion, ResearchEvent};
use serde_json::{Value, json};

fn author(c: &Config, candidate: i64) -> Author {
    Author {
        lane: "research".into(),
        model: Some("autoresearch".into()),
        model_revision: Some(0),
        turn_id: Some(format!("candidate-{candidate}")),
        session: Some(c.session),
    }
}

/// The forward protocol every scoreboard-fed row of an arena shares.
fn protocol(arena: ArenaId) -> String {
    nivra_core::hash::sha256_hex(format!("nivra-forward-scoreboard-v1:{arena}").as_bytes())
}

fn note(arenas: &ArenaStore, p: &Promotion, kind: &str, reason: Option<&str>, now: i64) {
    let _ = arenas.append_event(&ResearchEvent {
        night_id: None,
        arena: Some(p.arena),
        entity_kind: "promotion",
        entity_id: &p.candidate_id.to_string(),
        event_kind: kind,
        reason,
        body: None,
        at_ms: now,
    });
}

/// Register every promotion the library has not acknowledged yet. A retry
/// is idempotent: the library keeps the first entry for a version.
pub(crate) fn flush_library(
    c: &Config,
    cfg: &PlannerConfig,
    store: &mut Store,
    arenas: &mut ArenaStore,
    now: i64,
) -> Result<usize> {
    let library = Library::at(strategy_library::root(c)?);
    let mut registered = 0;
    for p in arenas.pending_library_registrations()? {
        match register(c, cfg, store, arenas, &library, &p, now) {
            Ok(()) => {
                arenas.mark_registered_in_library(p.candidate_id, now)?;
                note(arenas, &p, "library_registered", None, now);
                registered += 1;
            }
            Err(error) => {
                let reason = crate::runtime::harness::failure_reason(error.as_ref());
                note(
                    arenas,
                    &p,
                    "library_registration_failed",
                    Some(&reason),
                    now,
                );
                // A version the library refuses on its own review or
                // acceptance can never run; anything else is retried.
                if reason.starts_with("strategy_review") || reason.starts_with("library_acceptance")
                {
                    arenas.upsert_promotion(&Promotion {
                        state: PromotionState::Retired,
                        reason,
                        updated_ms: now.max(p.updated_ms),
                        ..p.clone()
                    })?;
                }
            }
        }
    }
    Ok(registered)
}

fn register(
    c: &Config,
    cfg: &PlannerConfig,
    store: &Store,
    arenas: &ArenaStore,
    library: &Library,
    p: &Promotion,
    now: i64,
) -> Result<()> {
    let candidate = arenas
        .candidate(p.candidate_id)?
        .ok_or("candidate_unknown")?;
    let validated = arenas
        .latest_scored(p.candidate_id, Tier::Validate)?
        .ok_or("validation_missing")?;
    let blob: Value = serde_json::from_str(
        validated
            .evidence_blob
            .as_deref()
            .ok_or("evaluation_evidence_missing")?,
    )?;
    let report = blob["report_sha256"]
        .as_str()
        .map(|sha| store.object(sha))
        .transpose()?;
    let source = store.object(&candidate.source_sha256)?;
    let params: Value = serde_json::from_slice(&store.object(&candidate.params_sha256)?)?;
    let author = author(c, candidate.id);
    match p.arena {
        ArenaId::CashSwing => {
            let report = report.unwrap_or_else(|| blob.to_string().into_bytes());
            library.register_swing(
                &source,
                &params,
                ist_date(p.since_ms),
                &report,
                blob["summary"].clone(),
                author,
                now,
            )?;
        }
        ArenaId::CashIntraday => {
            let report = report.ok_or("validation_report_missing")?;
            let value: Value = serde_json::from_slice(&report)?;
            let thresholds = cfg.strategy_acceptance.clone().unwrap_or_default();
            let accepted = acceptance::accept_parsed(
                &report,
                &value,
                &nivra_core::replay::digest(&report),
                &source,
                &thresholds,
            )
            .map_err(|_| "library_acceptance_refused")?;
            let review = review::review_source(
                &source,
                library.cached_review(&candidate.source_sha256).as_ref(),
                now,
            )
            .map_err(|_| "strategy_review_unsafe")?;
            library.register(&accepted, &review, author, now)?;
        }
        arena => {
            let slot = arena.slot().ok_or("arena_slot_missing")?;
            library.register_options(
                &source,
                &params,
                slot,
                &report.ok_or("validation_report_missing")?,
                blob["summary"].clone(),
                author,
                now,
            )?;
        }
    }
    Ok(())
}

/// What the forward step did to one promotion.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct Transition {
    pub candidate_id: i64,
    pub arena: ArenaId,
    pub from: PromotionState,
    pub to: PromotionState,
    pub reason: String,
}

/// Turn each live promotion's new scoreboard rows into forward rows and run
/// its sequential forward test. One arena's missing rows never hold another.
pub(crate) fn forward(
    settings: &AutoresearchSettings,
    store: &mut Store,
    arenas: &mut ArenaStore,
    now: i64,
) -> Result<Vec<Transition>> {
    let mut moved = Vec::new();
    for p in arenas.promotions()? {
        if !matches!(
            p.state,
            PromotionState::Forward | PromotionState::Eligible | PromotionState::Probation
        ) {
            continue;
        }
        let since = ist_date(p.since_ms);
        let recorded: std::collections::BTreeSet<_> = arenas
            .forward_rows_for_candidate(p.candidate_id)?
            .into_iter()
            .map(|r| r.session)
            .collect();
        for row in store.version_scores(&p.strategy_id, p.arena.sleeve(), p.arena.slot())? {
            if row.session < since || row.inconclusive.is_some() || recorded.contains(&row.session)
            {
                continue;
            }
            arenas.record_forward_row(
                p.candidate_id,
                &ForwardSessionRow {
                    session: row.session,
                    protocol_sha256: protocol(p.arena),
                    net_pnl: row.net_pnl,
                    max_drawdown_bps: i64::try_from(row.drawdown_bps).unwrap_or(i64::MAX),
                    trades: row.trades,
                    failures: row.failures,
                    refusals: row.refusals,
                },
                row.report_sha256.as_deref(),
                now,
            )?;
        }
        let rows = arenas.forward_rows_for_candidate(p.candidate_id)?;
        let validated = arenas
            .latest_scored(p.candidate_id, Tier::Validate)?
            .map(|e| evidence_of(e.evidence_blob.as_deref()))
            .transpose()?;
        let policy = settings
            .forward
            .policy(p.arena, validated.map(|e| e.max_drawdown_bps));
        let expected = Expectation {
            daily_mean: p.expected_daily_net.to_f64(),
            daily_sd: p.expected_sd.to_f64(),
        };
        let (to, reason) = match (p.state, forward_test(&rows, expected, &policy)) {
            (PromotionState::Forward, ForwardVerdict::Graduate) => {
                (PromotionState::Eligible, "forward_graduated")
            }
            (PromotionState::Forward, ForwardVerdict::Reject("forward_failures")) => {
                (PromotionState::Retired, "forward_failures")
            }
            (_, ForwardVerdict::Reject(reason)) => (PromotionState::Demoted, reason),
            _ => continue,
        };
        arenas.upsert_promotion(&Promotion {
            state: to,
            reason: reason.into(),
            updated_ms: now.max(p.updated_ms),
            ..p.clone()
        })?;
        note(arenas, &p, "forward_transition", Some(reason), now);
        if reason == "overfit_suspected" {
            overfit_finding(store, arenas, &p, &rows, now)?;
        }
        moved.push(Transition {
            candidate_id: p.candidate_id,
            arena: p.arena,
            from: p.state,
            to,
            reason: reason.into(),
        });
    }
    Ok(moved)
}

/// A version the forward boundary rejected as overfit leaves a negative
/// finding on its family, once, so the planner and the research lane see it.
fn overfit_finding(
    store: &mut Store,
    arenas: &ArenaStore,
    p: &Promotion,
    rows: &[ForwardSessionRow],
    now: i64,
) -> Result<()> {
    if store.has_finding(p.candidate_id, "negative")? {
        return Ok(());
    }
    let candidate = arenas.candidate(p.candidate_id)?;
    let net: f64 = rows.iter().map(|r| r.net_pnl.to_f64()).sum();
    let claim = format!(
        "Forward test rejected {} as overfit: {} sessions averaged {:.2} against an expected {:.2} a day.",
        p.strategy_id,
        rows.len(),
        if rows.is_empty() {
            0.
        } else {
            net / rows.len() as f64
        },
        p.expected_daily_net.to_f64()
    );
    store.record_finding(&NewFinding {
        arena: Some(p.arena.as_str()),
        candidate_id: Some(p.candidate_id),
        idea_id: candidate.as_ref().and_then(|c| c.idea_id),
        family: candidate.as_ref().and_then(|c| c.family),
        kind: "negative",
        claim: &claim,
        scope: &format!("{} forward sessions after validation", p.arena),
        counterevidence: "The validation look passed on held-out data.",
        next_test: "Do not mutate this family further; test a different mechanism.",
        evidence_digest: None,
        now,
    })?;
    Ok(())
}

/// Publish every promotion's rung. A forward version is offered as
/// `probation` while its arena has no eligible version, when the owner
/// allows it.
pub(crate) fn publish_rungs(
    c: &Config,
    settings: &AutoresearchSettings,
    arenas: &ArenaStore,
) -> Result<bool> {
    let promotions = arenas.promotions()?;
    let empty = |arena: ArenaId| {
        !promotions.iter().any(|p| {
            p.arena == arena
                && matches!(
                    p.state,
                    PromotionState::Eligible | PromotionState::Probation
                )
        })
    };
    let mut rungs = Vec::new();
    for p in &promotions {
        let rung = match p.state {
            PromotionState::Forward if settings.forward.probation_when_empty && empty(p.arena) => {
                Rung::Probation
            }
            PromotionState::Forward => Rung::Candidate,
            PromotionState::Eligible | PromotionState::Probation => Rung::Eligible,
            PromotionState::Demoted => Rung::Demoted,
            PromotionState::Retired => Rung::Retired,
        };
        let sessions = arenas.forward_rows_for_candidate(p.candidate_id)?.len() as u32;
        rungs.push(PublishedRung {
            version: p.strategy_id.clone(),
            sleeve: p.arena.sleeve(),
            slot: p.arena.slot(),
            rung,
            reason: if rung == Rung::Probation {
                "probation_no_eligible_version".into()
            } else {
                p.reason.clone()
            },
            clean_sessions: sessions,
            required_sessions: settings.forward.policy(p.arena, None).min_sessions as u32,
            at_ms: p.since_ms,
        });
    }
    Library::at(strategy_library::root(c)?).publish_rungs(&Rungs::new(rungs))
}

/// Each promoted version's forward test, for the research lane, the desk
/// brief and the dashboard. `strategy_id` narrows it to one version.
pub(crate) fn status(arenas: &ArenaStore, strategy_id: Option<&str>) -> Result<Value> {
    let mut out = Vec::new();
    let mut histories = arenas.forward_histories()?;
    for p in arenas.promotions()? {
        if strategy_id.is_some_and(|id| !p.strategy_id.starts_with(id)) {
            continue;
        }
        let rows = histories.remove(&p.candidate_id).unwrap_or_default();
        let net: f64 = rows.iter().map(|r| r.net_pnl.to_f64()).sum();
        out.push(json!({
            "candidate_id":p.candidate_id,"arena":p.arena,"strategy_id":p.strategy_id,
            "state":p.state,"reason":p.reason,"since_ms":p.since_ms,
            "sessions":rows.len(),"trades":rows.iter().map(|r| r.trades).sum::<u64>(),
            "forward_net":net,
            "forward_mean":if rows.is_empty() { 0. } else { net / rows.len() as f64 },
            "expected_daily_net":p.expected_daily_net,"expected_sd":p.expected_sd,
            "worst_drawdown_bps":rows.iter().map(|r| r.max_drawdown_bps).max(),
            "statistically_confirmed":statistically_confirmed(&rows),
        }));
    }
    Ok(json!({"forward_tests":out,"evidence_only":true,"execution_authorized":false}))
}
