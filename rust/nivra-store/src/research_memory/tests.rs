use super::*;
use chrono::NaiveDate;
use nivra_core::autoresearch::{Comparator, ModelOutage, Verdict, keep, usd_micros};
use nivra_core::autoresearch::{Regime, Score, Stage};
use nivra_core::finance::Amount;
use std::os::unix::fs::PermissionsExt;

fn day() -> NaiveDate {
    "2026-11-27".parse().unwrap()
}

fn limits(variants: u32) -> DayLimits {
    DayLimits {
        variants,
        turns: 4,
        calls: 20,
        usd_micros: usd_micros(1.0),
    }
}

fn campaign(store: &mut Store, cap: u32) -> Campaign {
    store
        .ensure_campaign(&NewCampaign {
            name: "bars-v1",
            segment: "nse_eq",
            manifest: b"{\"window\":\"frozen\"}",
            development_from: "2025-11-01".parse().unwrap(),
            development_to: "2026-11-26".parse().unwrap(),
            selection_from: "2026-08-26".parse().unwrap(),
            trial_cap: cap,
            now: 1,
        })
        .unwrap()
}

fn idea(store: &mut Store, campaign: Option<i64>, mechanism: &str) -> Idea {
    store
        .record_idea(&NewIdea {
            campaign_id: campaign,
            origin_request_key: None,
            family: "breakout",
            regime: Regime::Trend,
            mechanism,
            hypothesis: "Breakouts on volume continue for a day",
            falsifier: "Net P&L after costs is not above cash",
            comparator: "cash",
            parent_experiment_id: None,
            now: 2,
        })
        .unwrap()
        .0
}

fn submit<'a>(
    campaign: i64,
    idea: i64,
    key: &'a str,
    blob: &'a str,
    generation: i64,
) -> Submission<'a> {
    Submission {
        campaign_id: campaign,
        idea_id: idea,
        stage: Stage::Bars,
        quote_window: None,
        source_path: "scripts/breakout.py",
        source_blob: blob,
        params_blob: blob,
        manifest_blob: blob,
        evaluator_digest: nivra_core::autoresearch::EVALUATOR,
        experiment_key: key,
        lease_generation: generation,
        deadline_ms: 10_000,
        day: day(),
        limits: limits(4),
        now: 3,
    }
}

fn scored(net: i64, blob: &str) -> Outcome {
    let score = Score {
        net_pnl: Amount::from_integer(net),
        max_drawdown_bps: 50,
        closed_trades: 11,
        open_positions: 0,
    };
    Outcome::Scored {
        decision: keep(
            &score,
            &[Comparator::Cash],
            nivra_core::autoresearch::Rule {
                max_drawdown_bps: 300,
                require_flat: false,
            },
        ),
        score,
        report_blob: blob.to_owned(),
    }
}

#[test]
fn a_trial_is_reserved_once_per_key_and_counted_against_the_campaign() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let campaign = campaign(&mut store, 2);
    let blob = store.put_object(b"def on_bars(): pass").unwrap();
    let lease = store
        .acquire_lease("coordinator", "test", 1, 0, 1_000, &|_| true)
        .unwrap()
        .unwrap();
    let first = idea(&mut store, Some(campaign.id), "volume breakout");
    let Reserved::New(experiment, attempt) = store
        .reserve(&submit(
            campaign.id,
            first.id,
            &"a".repeat(64),
            &blob,
            lease.generation,
        ))
        .unwrap()
    else {
        panic!("first submission reserves a trial");
    };
    assert_eq!(experiment.ordinal, 1);
    // A duplicate submission returns the same record and spends nothing.
    assert!(matches!(
        store
            .reserve(&submit(
                campaign.id,
                first.id,
                &"a".repeat(64),
                &blob,
                lease.generation
            ))
            .unwrap(),
        Reserved::Existing(ref same) if same.id == experiment.id
    ));
    // The lease holder starts the attempt once; a stale generation cannot.
    assert!(
        !store
            .start_attempt(attempt.id, lease.generation + 1, 4)
            .unwrap()
    );
    assert!(
        store
            .start_attempt(attempt.id, lease.generation, 4)
            .unwrap()
    );
    assert!(
        !store
            .start_attempt(attempt.id, lease.generation, 4)
            .unwrap()
    );
    // A preemption keeps the trial and runs a second attempt of the same key.
    let preempted = Outcome::Preempted {
        reason: "decision_preempted".into(),
    };
    assert!(
        store
            .finish(attempt.id, lease.generation, &preempted, 5)
            .unwrap()
    );
    let again = store
        .next_attempt(experiment.id, lease.generation, 20_000, 6)
        .unwrap();
    assert_eq!(again.attempt_no, 2);
    assert!(
        store
            .finish(again.id, lease.generation, &scored(-10, &blob), 7)
            .unwrap()
    );
    assert!(
        !store
            .finish(again.id, lease.generation, &scored(99, &blob), 8)
            .unwrap()
    );
    assert_eq!(store.trials(campaign.id).unwrap(), 1);
    let done = store.experiment(experiment.id).unwrap().unwrap();
    assert_eq!(done.verdict.as_deref(), Some("reject"));
    // A family is closed by its own run of rejects, whatever it is named.
    assert_eq!(store.closed_families(campaign.id, 1).unwrap(), ["breakout"]);
    assert!(store.closed_families(campaign.id, 2).unwrap().is_empty());
    assert_eq!(
        store.idea(first.id).unwrap().unwrap().status,
        IdeaStatus::Rejected
    );
    assert_eq!(store.day_spend(day()).unwrap().variants, 1);

    let second = idea(&mut store, Some(campaign.id), "gap reversal");
    assert!(matches!(
        store
            .reserve(&submit(
                campaign.id,
                second.id,
                &"b".repeat(64),
                &blob,
                lease.generation
            ))
            .unwrap(),
        Reserved::New(..)
    ));
    let third = idea(&mut store, Some(campaign.id), "range fade");
    assert_eq!(
        store
            .reserve(&submit(
                campaign.id,
                third.id,
                &"c".repeat(64),
                &blob,
                lease.generation
            ))
            .unwrap(),
        Reserved::Refused("trial_allowance_spent")
    );
}

#[test]
fn trial_sixty_one_is_refused_and_confirmation_opens_once_across_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let campaign = campaign(&mut store, 60);
    let blob = store.put_object(b"frozen evidence").unwrap();
    let lease = store
        .acquire_lease("coordinator", "test", 1, 0, 1_000, &|_| true)
        .unwrap()
        .unwrap();
    let mut finalist = None;
    for trial in 1..=61 {
        let proposal = idea(
            &mut store,
            Some(campaign.id),
            &format!("hypothesis {trial}"),
        );
        let key = format!("{trial:064x}");
        let mut submission = submit(campaign.id, proposal.id, &key, &blob, lease.generation);
        submission.day = day()
            .checked_add_days(chrono::Days::new(u64::from((trial - 1) / 30)))
            .unwrap();
        submission.limits = limits(30);
        let reserved = store.reserve(&submission).unwrap();
        if trial == 61 {
            assert_eq!(reserved, Reserved::Refused("trial_allowance_spent"));
            break;
        }
        let Reserved::New(experiment, attempt) = reserved else {
            panic!("trial {trial}: {reserved:?}")
        };
        assert_eq!(experiment.ordinal, trial);
        let outcome = scored(if trial == 1 { 10 } else { -10 }, &blob);
        store
            .finish(attempt.id, lease.generation, &outcome, 4)
            .unwrap();
        if trial == 1 {
            finalist = Some(experiment.id);
        }
    }
    assert_eq!(store.trials(campaign.id).unwrap(), 60);
    let from = "2026-12-01".parse().unwrap();
    let to = "2027-01-31".parse().unwrap();
    let finalist = finalist.unwrap();
    assert!(
        store
            .freeze_finalist(campaign.id, finalist, from, to)
            .unwrap()
    );
    assert!(store.holdout_overlaps(from, to).unwrap());
    assert_eq!(store.holdout_windows().unwrap(), vec![(from, to)]);
    assert!(store.open_holdout_once(campaign.id).unwrap());
    assert!(
        store
            .finish_holdout(campaign.id, "reject", Some(&blob))
            .unwrap()
    );
    drop(store);
    let mut store = Store::open(dir.path()).unwrap();
    assert!(!store.open_holdout_once(campaign.id).unwrap());
    assert!(
        !store
            .freeze_finalist(campaign.id, finalist, from, to)
            .unwrap()
    );
    let record = store.holdout(campaign.id).unwrap().unwrap();
    assert_eq!(record.verdict.as_deref(), Some("reject"));
    assert_eq!(record.evidence.as_deref(), Some(blob.as_str()));
    let history = store
        .history(&HistoryQuery {
            campaign_id: Some(campaign.id),
            family: None,
            mechanism: Some("hypothesis 2"),
            parent_experiment_id: None,
            before_id: None,
            limit: 20,
        })
        .unwrap();
    assert_eq!(history.experiments[0].verdict.as_deref(), Some("reject"));
    a_confirmed_finalist_translates_past_the_cap_and_a_sharpe_is_read_once();
}

/// A confirmed finalist translates past a spent cap, and a scored report's
/// Sharpe is read once.
fn a_confirmed_finalist_translates_past_the_cap_and_a_sharpe_is_read_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let campaign = campaign(&mut store, 2);
    let blob = store.put_object(b"frozen evidence").unwrap();
    let lease = store
        .acquire_lease("coordinator", "test", 1, 0, 1_000, &|_| true)
        .unwrap()
        .unwrap();
    let mut scored_ids = Vec::new();
    for trial in 1..=2 {
        let proposal = idea(&mut store, Some(campaign.id), &format!("bars {trial}"));
        let key = format!("{trial:064x}");
        let Reserved::New(experiment, attempt) = store
            .reserve(&submit(
                campaign.id,
                proposal.id,
                &key,
                &blob,
                lease.generation,
            ))
            .unwrap()
        else {
            panic!("bar trial {trial}")
        };
        let outcome = scored(if trial == 1 { 10 } else { -10 }, &blob);
        store
            .finish(attempt.id, lease.generation, &outcome, 4)
            .unwrap();
        scored_ids.push(experiment.id);
    }
    let finalist = scored_ids[0];
    // Uncached rows name their report; a cached Sharpe, even an absent one,
    // is read back without it and leaves the score as it was.
    let uncached = store.bar_sharpes(campaign.id, &blob, -1).unwrap();
    assert_eq!(
        uncached.iter().map(|row| row.sharpe).collect::<Vec<_>>(),
        [None, None]
    );
    assert_eq!(uncached[0].report_blob.as_deref(), Some(blob.as_str()));
    let score = store.experiment(finalist).unwrap().unwrap().score;
    store.cache_sharpe(finalist, Some(1.5)).unwrap();
    store.cache_sharpe(scored_ids[1], None).unwrap();
    let cached = store
        .bar_sharpes(campaign.id, &blob, scored_ids[1])
        .unwrap();
    assert_eq!((cached.len(), cached[0].sharpe), (1, Some(Some(1.5))));
    assert_eq!(
        store.bar_sharpes(campaign.id, &blob, finalist).unwrap()[0].sharpe,
        Some(None)
    );
    assert_eq!(store.experiment(finalist).unwrap().unwrap().score, score);
    let translate = |store: &mut Store, trial: u32| {
        let (proposal, _) = store
            .record_idea(&NewIdea {
                campaign_id: Some(campaign.id),
                origin_request_key: None,
                family: "breakout",
                regime: Regime::Trend,
                mechanism: &format!("translation {trial}"),
                hypothesis: "The confirmed breakout survives quotes",
                falsifier: "Net P&L after costs is not above cash",
                comparator: "cash",
                parent_experiment_id: Some(finalist),
                now: 2,
            })
            .unwrap();
        let key = format!("{:064x}", 100 + trial);
        let mut submission = submit(campaign.id, proposal.id, &key, &blob, lease.generation);
        submission.stage = Stage::QuoteReplay;
        submission.limits = limits(30);
        store.reserve(&submission).unwrap()
    };
    // The cap binds until the finalist passes confirmation.
    assert_eq!(
        translate(&mut store, 0),
        Reserved::Refused("trial_allowance_spent")
    );
    let (from, to) = ("2026-08-26".parse().unwrap(), "2026-11-26".parse().unwrap());
    assert!(
        store
            .freeze_finalist(campaign.id, finalist, from, to)
            .unwrap()
    );
    // Selection-window confirmation reuses already-seen dates, so it does not
    // seal the campaign's development window or block a second campaign from
    // confirming on the same selection window.
    assert!(!store.holdout_overlaps(from, to).unwrap());
    assert!(store.holdout_windows().unwrap().is_empty());
    let second_campaign = store
        .ensure_campaign(&NewCampaign {
            name: "bars-v2",
            segment: "nse_eq",
            manifest: b"{\"window\":\"frozen\"}",
            development_from: "2025-11-01".parse().unwrap(),
            development_to: "2026-11-26".parse().unwrap(),
            selection_from: "2026-08-26".parse().unwrap(),
            trial_cap: 2,
            now: 1,
        })
        .unwrap();
    let second_idea = idea(&mut store, Some(second_campaign.id), "bars second");
    let Reserved::New(second_exp, second_att) = store
        .reserve(&submit(
            second_campaign.id,
            second_idea.id,
            &format!("{:064x}", 200),
            &blob,
            lease.generation,
        ))
        .unwrap()
    else {
        panic!("second campaign bar trial");
    };
    store
        .finish(second_att.id, lease.generation, &scored(12, &blob), 4)
        .unwrap();
    assert!(
        store
            .freeze_finalist(second_campaign.id, second_exp.id, from, to)
            .unwrap()
    );
    assert!(store.open_holdout_once(campaign.id).unwrap());
    assert!(
        store
            .finish_holdout(campaign.id, "keep", Some(&blob))
            .unwrap()
    );
    let allowance = nivra_core::autoresearch::TRANSLATION_TRIALS;
    for trial in 1..=allowance {
        assert!(
            matches!(translate(&mut store, trial), Reserved::New(ref e, _) if e.ordinal == 2 + trial),
            "translation {trial}"
        );
    }
    assert_eq!(
        translate(&mut store, allowance + 1),
        Reserved::Refused("trial_allowance_spent")
    );
}

#[test]
fn a_revised_archive_removes_old_authority_but_keeps_the_trial_and_report() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let campaign = campaign(&mut store, 60);
    let lease = store
        .acquire_lease("coordinator", "test", 1, 0, 1_000, &|_| true)
        .unwrap()
        .unwrap();
    let old_manifest = store.put_object(b"{\"snapshot\":\"old\"}").unwrap();
    let new_manifest = store.put_object(b"{\"snapshot\":\"new\"}").unwrap();
    let report = store.put_object(b"old report").unwrap();
    let mut kept = Vec::new();
    for (index, manifest) in [&old_manifest, &old_manifest].into_iter().enumerate() {
        let proposal = idea(
            &mut store,
            Some(campaign.id),
            &format!("hypothesis {index}"),
        );
        let key = format!("{:064x}", index + 1);
        let mut submission = submit(campaign.id, proposal.id, &key, &report, lease.generation);
        submission.manifest_blob = manifest;
        let Reserved::New(experiment, attempt) = store.reserve(&submission).unwrap() else {
            panic!("reserve")
        };
        store
            .finish(attempt.id, lease.generation, &scored(10, &report), 4)
            .unwrap();
        kept.push(experiment.id);
    }
    assert_eq!(store.cells(campaign.id).unwrap().len(), 1);
    store
        .invalidate_old_bar_scores(campaign.id, &new_manifest, 5)
        .unwrap();
    let old = store.experiment(kept[0]).unwrap().unwrap();
    assert_eq!(
        (old.status.as_str(), old.reason.as_deref()),
        ("failed", Some("archive_bars_snapshot_changed"))
    );
    assert_eq!(old.report_blob.as_deref(), Some(report.as_str()));
    assert!(store.cells(campaign.id).unwrap().is_empty());
    assert_eq!(
        store.trials(campaign.id).unwrap(),
        2,
        "a spent trial stays counted"
    );
}

/// A holder whose process lives but has hung past its lease's expiry no
/// longer blocks the loop: the next worker reclaims the lease with a new
/// generation, which fences the hung holder's writes.
#[test]
fn a_hung_holder_loses_its_lease_once_it_expires() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let hung = store
        .acquire_lease("coordinator", "controller", 10, 0, 100, &|_| true)
        .unwrap()
        .unwrap();
    assert!(
        store
            .acquire_lease("coordinator", "timer", 11, 99, 100, &|_| true)
            .unwrap()
            .is_none()
    );
    let taken = store
        .acquire_lease("coordinator", "timer", 11, 100, 100, &|_| true)
        .unwrap()
        .expect("an expired lease of a live but hung holder is reclaimed");
    assert_eq!(taken.generation, hung.generation + 1);
    assert!(store.generation_current(taken.generation).unwrap());
    assert!(!store.generation_current(hung.generation).unwrap());
}

#[test]
fn leases_hold_while_their_holder_lives_and_budgets_settle_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let held = store
        .acquire_lease("coordinator", "controller", 10, 0, 100, &|_| true)
        .unwrap()
        .unwrap();
    assert!(
        store
            .acquire_lease("coordinator", "timer", 11, 50, 100, &|_| true)
            .unwrap()
            .is_none(),
        "an unexpired lease of a live holder authorizes no second worker"
    );
    let taken = store
        .acquire_lease("coordinator", "timer", 11, 50, 100, &|_| false)
        .unwrap()
        .unwrap();
    assert_eq!(taken.generation, held.generation + 1);
    // A holder that died mid-turn frees the lease at once, not at its expiry,
    // so a restarted controller does not wait out a multi-hour turn timeout.
    let reclaimed = store
        .acquire_lease("coordinator", "controller:12", 12, 51, 100, &|_| false)
        .unwrap()
        .expect("a dead holder's unexpired lease is taken over");
    assert_eq!(reclaimed.generation, taken.generation + 1);

    let limits = limits(1);
    assert_eq!(
        store
            .reserve_turn("turn-1", day(), 8, 400_000, &limits, 1)
            .unwrap(),
        Ok(())
    );
    assert_eq!(
        store
            .reserve_turn("turn-2", day(), 8, 700_000, &limits, 2)
            .unwrap(),
        Err("day_usd_exhausted")
    );
    assert!(store.settle_turn("turn-1", 3, 120_000).unwrap());
    assert!(!store.settle_turn("turn-1", 3, 120_000).unwrap());
    let spent = store.day_spend(day()).unwrap();
    assert_eq!(
        (spent.turns, spent.calls, spent.usd_micros),
        (1, 3, 120_000)
    );
    // An unanswered turn keeps its calls but is not one of the day's turns, and
    // the next answered turn ends the outage.
    let outage = |turns, last_ms| ModelOutage { turns, last_ms };
    for (key, now) in [("turn-3", 30), ("turn-4", 40)] {
        store
            .reserve_turn(key, day(), 1, 0, &self::limits(9), now)
            .unwrap()
            .unwrap();
        assert!(store.settle_unanswered_turn(key, 2, 0).unwrap());
        assert!(!store.settle_turn(key, 8, 0).unwrap());
    }
    assert_eq!(store.model_outage().unwrap(), outage(2, 40));
    let spent = store.day_spend(day()).unwrap();
    assert_eq!((spent.turns, spent.calls), (1, 7));
    store
        .reserve_turn("turn-5", day(), 1, 0, &self::limits(9), 50)
        .unwrap()
        .unwrap();
    store.settle_turn("turn-5", 1, 0).unwrap();
    assert_eq!(store.model_outage().unwrap(), outage(0, 0));
    let tomorrow = day().succ_opt().unwrap();
    assert_eq!(store.day_spend(tomorrow).unwrap(), DaySpend::default());
}

#[test]
fn one_skill_revision_stays_active_and_a_backup_restores_every_referenced_object() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let campaign = campaign(&mut store, 10);
    let blob = store.put_object(b"report bytes").unwrap();
    let idea = idea(&mut store, Some(campaign.id), "volume breakout");
    let Reserved::New(experiment, attempt) = store
        .reserve(&submit(campaign.id, idea.id, &"d".repeat(64), &blob, 1))
        .unwrap()
    else {
        panic!("reserved");
    };
    store.finish(attempt.id, 1, &scored(80, &blob), 4).unwrap();
    assert_eq!(store.cells(campaign.id).unwrap().len(), 1);
    let finding = store
        .record_finding(&NewFinding {
            idea_id: None,
            experiment_id: Some(experiment.id),
            kind: "positive",
            claim: "Volume breakouts beat cash after costs",
            scope: "NSE cash, daily bars",
            counterevidence: "Two losing months",
            next_test: "Tighten the exit",
            now: 5,
        })
        .unwrap();
    assert_eq!(finding.evidence_digest.as_deref(), Some(blob.as_str()));

    let (draft, new) = store
        .propose_skill(
            "fold-check",
            b"---\nname: fold-check\n---\n",
            &[finding.id],
            6,
        )
        .unwrap();
    assert!(new);
    store
        .review_skill(
            "fold-check",
            &draft.digest,
            true,
            "works twice",
            "review",
            7,
        )
        .unwrap();
    let (next, _) = store
        .propose_skill("fold-check", b"---\nname: fold-check\n---\nv2\n", &[], 8)
        .unwrap();
    assert_eq!(next.parent_digest.as_deref(), Some(draft.digest.as_str()));
    store
        .review_skill("fold-check", &next.digest, true, "better", "review", 9)
        .unwrap();
    let approved = store.skills(Some("approved")).unwrap();
    assert_eq!(approved.len(), 1);
    assert_eq!(approved[0].digest, next.digest);

    let backup = dir.path().join("backup");
    let report = store.backup(&backup).unwrap();
    assert!(report.objects >= 4);
    // Restore into a fresh root and resolve the original evidence there.
    let restored_root = dir.path().join("restored");
    std::fs::create_dir(&restored_root).unwrap();
    for entry in ["research.sqlite", "objects"] {
        std::process::Command::new("cp")
            .arg("-a")
            .arg(backup.join(entry))
            .arg(&restored_root)
            .status()
            .unwrap();
    }
    assert_eq!(verify(&restored_root).unwrap(), report);
    let restored = Store::open(&restored_root).unwrap();
    let evidence = restored.finding(finding.id).unwrap().unwrap();
    assert_eq!(
        restored
            .object(evidence.evidence_digest.as_deref().unwrap())
            .unwrap(),
        b"report bytes"
    );
    // A damaged object fails verification.
    let damaged = objects::object_path(&restored_root, &blob).unwrap();
    std::fs::set_permissions(&damaged, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(&damaged, b"tampered").unwrap();
    assert_eq!(
        verify(&restored_root).unwrap_err(),
        Error("research_object_digest_mismatch")
    );
    assert_eq!(Verdict::Keep.as_str(), "keep");
}

#[test]
fn v2_migrates_in_place_and_unassigned_ideas_and_findings_are_retained() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("research.sqlite");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        // Recreate the v2 schema where idea.campaign_id was NOT NULL.
        let v2_schema = SCHEMA.replacen(
            "campaign_id INTEGER REFERENCES campaign(id),",
            "campaign_id INTEGER NOT NULL REFERENCES campaign(id),",
            1,
        );
        conn.execute_batch(&v2_schema.replace("  passed_holdout INTEGER,", ""))
            .unwrap();
        conn.execute_batch(
            "INSERT INTO research_funnel(night,updated_at_ms) VALUES('2026-10-29',1)",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO campaign(id,name,segment,protocol_version,manifest_digest,development_from,development_to,selection_from,trial_cap,status,created_at_ms)
             VALUES(1,'bars-v2','nse_eq',2,'m','2025-11-01','2026-11-26','2026-08-26',10,'active',1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO idea(id,campaign_id,family,regime,mechanism_key,hypothesis,falsifier,comparator,status,created_at_ms)
             VALUES(1,1,'breakout','trend','breakout-old','old','none','cash','kept',2)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO experiment(id,campaign_id,idea_id,stage,source_path,source_blob,params_blob,manifest_blob,evaluator_digest,experiment_key,ordinal,status,created_at_ms,updated_at_ms)
             VALUES(1,1,1,'bars','scripts/old.py','s','p','m','e','k',1,'scored',3,3)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO finding(id,idea_id,experiment_id,kind,claim,scope,counterevidence,next_test,created_at_ms)
             VALUES(1,1,1,'positive','old worked','bars','none','next',4)",
            [],
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 2_i64).unwrap();
    }

    let mut store = Store::open(dir.path()).unwrap();
    let version: i64 = store
        .db
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(version, SCHEMA_VERSION);
    let old = "2026-10-29".parse().unwrap();
    let new = "2026-10-30".parse().unwrap();
    assert_eq!(store.funnel(old).unwrap().unwrap().passed_holdout, None);
    store
        .funnel_count(new, FunnelCount::PassedHoldout, 2)
        .unwrap();
    let night = store.funnel(new).unwrap().unwrap();
    assert_eq!((night.passed_holdout, night.registrations), (Some(1), 0));
    assert_eq!(store.idea(1).unwrap().unwrap().campaign_id, Some(1));
    assert_eq!(store.finding(1).unwrap().unwrap().experiment_id, Some(1));

    // Unassigned ideas and findings can be stored with campaign_id = NULL.
    let day_idea = idea(&mut store, None, "opening gap fade");
    assert_eq!(day_idea.campaign_id, None);
    let (dup, existing) = store
        .record_idea(&NewIdea {
            campaign_id: None,
            origin_request_key: None,
            family: "breakout",
            regime: Regime::Trend,
            mechanism: "opening gap fade",
            hypothesis: "Gap fades",
            falsifier: "Does not fade",
            comparator: "cash",
            parent_experiment_id: None,
            now: 10,
        })
        .unwrap();
    assert!(existing);
    assert_eq!(dup.id, day_idea.id);

    let idea_finding = store
        .record_finding(&NewFinding {
            idea_id: Some(day_idea.id),
            experiment_id: None,
            kind: "inconclusive",
            claim: "Opening gap fades only on low VIX days",
            scope: "intraday tape",
            counterevidence: "Trend days run away",
            next_test: "Test in bars campaign",
            now: 11,
        })
        .unwrap();
    let standalone_finding = store
        .record_finding(&NewFinding {
            idea_id: None,
            experiment_id: None,
            kind: "negative",
            claim: "Wide spread names fail slippage gate",
            scope: "cash equities",
            counterevidence: "Liquid top-50 ok",
            next_test: "Restrict to top-50",
            now: 12,
        })
        .unwrap();

    // History returns unassigned ideas and unattached findings even with an active campaign filter.
    let history = store
        .history(&HistoryQuery {
            campaign_id: Some(1),
            family: None,
            mechanism: None,
            parent_experiment_id: None,
            before_id: None,
            limit: 20,
        })
        .unwrap();
    assert!(history.ideas.iter().any(|i| i.id == day_idea.id));
    assert!(history.findings.iter().any(|f| f.id == idea_finding.id));
    assert!(
        history
            .findings
            .iter()
            .any(|f| f.id == standalone_finding.id)
    );
    assert_eq!(store.unassigned_ideas(10).unwrap().len(), 1);
    assert_eq!(store.unattached_findings(10).unwrap().len(), 1);

    // Adopting by mechanism binds the unassigned idea to the active campaign without duplicating it.
    let (adopted, existing) = store
        .record_idea(&NewIdea {
            campaign_id: Some(1),
            origin_request_key: None,
            family: "breakout",
            regime: Regime::Trend,
            mechanism: "opening gap fade",
            hypothesis: "Gap fades",
            falsifier: "Does not fade",
            comparator: "cash",
            parent_experiment_id: None,
            now: 13,
        })
        .unwrap();
    assert!(existing);
    assert_eq!(adopted.id, day_idea.id);
    assert_eq!(adopted.campaign_id, Some(1));
    assert!(store.unassigned_ideas(10).unwrap().is_empty());

    // Direct reserve of a still-unassigned idea binds it atomically when admitted,
    // and leaves it unassigned if refused.
    let second_unassigned = idea(&mut store, None, "vwap mean reversion");
    let blob = store.put_object(b"def on_bars(): pass").unwrap();
    let refused = store
        .reserve(&Submission {
            limits: limits(0),
            ..submit(1, second_unassigned.id, &"f".repeat(64), &blob, 1)
        })
        .unwrap();
    assert_eq!(refused, Reserved::Refused("day_variants_exhausted"));
    assert_eq!(
        store
            .idea(second_unassigned.id)
            .unwrap()
            .unwrap()
            .campaign_id,
        None
    );

    let Reserved::New(exp, _) = store
        .reserve(&submit(1, second_unassigned.id, &"f".repeat(64), &blob, 1))
        .unwrap()
    else {
        panic!("expected reservation to adopt unassigned idea");
    };
    assert_eq!(exp.campaign_id, 1);
    assert_eq!(
        store
            .idea(second_unassigned.id)
            .unwrap()
            .unwrap()
            .campaign_id,
        Some(1)
    );
}

/// Schema 5 from schema 4, and from a schema 5 dev record that added only
/// one of its two columns: every writable open ends with both, and a night
/// in progress at the upgrade starts counting holdout passes.
#[test]
fn schema_5_is_completed_from_v4_or_from_either_half() {
    let funnel = "  passed_holdout INTEGER,\n";
    let decision = "  incumbent TEXT,\n";
    for (version, dropped) in [
        (4_i64, vec![funnel, decision]),
        (5, vec![funnel]),
        (5, vec![decision]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        {
            let conn = Connection::open(dir.path().join("research.sqlite")).unwrap();
            let schema = dropped
                .iter()
                .fold(SCHEMA.to_owned(), |s, column| s.replacen(column, "", 1));
            assert_ne!(schema, SCHEMA);
            conn.execute_batch(&schema).unwrap();
            conn.execute_batch(
                "INSERT INTO research_funnel(night,updated_at_ms) VALUES('2026-10-29',1)",
            )
            .unwrap();
            conn.pragma_update(None, "user_version", version).unwrap();
        }
        let store = Store::open(dir.path()).unwrap();
        for (table, column) in [
            ("research_funnel", "passed_holdout"),
            ("desk_decision", "incumbent"),
        ] {
            let has: bool = store
                .db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)",
                    [table, column],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(has, "{version} {dropped:?} {column}");
        }
        let night = "2026-10-29".parse().unwrap();
        store
            .funnel_count(night, FunnelCount::PassedHoldout, 2)
            .unwrap();
        assert_eq!(
            store.funnel(night).unwrap().unwrap().passed_holdout,
            Some(1)
        );
        let version: i64 = store
            .db
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
    }
}
