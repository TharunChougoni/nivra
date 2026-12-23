use super::*;
use chrono::NaiveDate;
use nivra_core::autoresearch::{ModelOutage, usd_micros};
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
    store
        .release_lease("coordinator", "timer", taken.generation)
        .unwrap();
    let next = store
        .acquire_lease("coordinator", "timer", 11, 101, 100, &|_| true)
        .unwrap()
        .unwrap();
    assert_eq!(next.generation, taken.generation + 1);
    let expired = store
        .acquire_lease("coordinator", "timer", 11, 201, 100, &|_| true)
        .unwrap()
        .unwrap();
    assert_eq!(expired.generation, next.generation + 1);
    store
        .release_lease("coordinator", "timer", next.generation)
        .unwrap();
    assert!(
        store
            .acquire_lease("coordinator", "other", 12, 202, 100, &|_| true)
            .unwrap()
            .is_none()
    );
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
    // A crashed turn settles to its last checkpointed actual spend rather than
    // freezing its upfront worst-case reservation across the whole night.
    let crashed_day = day().succ_opt().unwrap();
    let big_limits = DayLimits {
        variants: 100,
        turns: 10,
        calls: 5_000,
        usd_micros: 50_000_000,
    };
    store
        .reserve_turn("turn-oom", crashed_day, 5_000, 50_000_000, &big_limits, 60)
        .unwrap()
        .unwrap();
    assert!(store.checkpoint_turn("turn-oom", 9, 22_488).unwrap());
    // Monotone checkpointing never rewinds on a stale update.
    assert!(store.checkpoint_turn("turn-oom", 4, 10_000).unwrap());
    assert_eq!(store.settle_abandoned_turns(None).unwrap(), 1);
    let spent = store.day_spend(crashed_day).unwrap();
    assert_eq!((spent.turns, spent.calls, spent.usd_micros), (1, 9, 22_488));
    assert!(big_limits.variant_refusal(&spent).is_none());
    // A turn that failed before any checkpoint releases its full reservation.
    store
        .reserve_turn("turn-err", crashed_day, 4_991, 49_977_512, &big_limits, 70)
        .unwrap()
        .unwrap();
    assert!(store.settle_turn_to_checkpoint("turn-err").unwrap());
    let spent = store.day_spend(crashed_day).unwrap();
    assert_eq!((spent.turns, spent.calls, spent.usd_micros), (2, 9, 22_488));
    let tomorrow = crashed_day.succ_opt().unwrap();
    assert_eq!(store.day_spend(tomorrow).unwrap(), DaySpend::default());
}

#[test]
fn one_skill_revision_stays_active_and_a_backup_restores_every_referenced_object() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let blob = store.put_object(b"report bytes").unwrap();
    let finding = store
        .record_finding(&NewFinding {
            arena: Some("cash_swing"),
            candidate_id: None,
            idea_id: None,
            family: Some(7),
            kind: "positive",
            claim: "Volume breakouts beat cash after costs",
            scope: "NSE cash, daily bars",
            counterevidence: "Two losing months",
            next_test: "Tighten the exit",
            evidence_digest: Some(&blob),
            now: 5,
        })
        .unwrap();
    assert_eq!(
        store
            .findings(&FindingQuery {
                arena: Some("cash_swing"),
                family: Some(7),
                limit: 5,
                ..FindingQuery::default()
            })
            .unwrap(),
        vec![finding.clone()]
    );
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
    assert!(report.objects >= 3);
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
    let damaged = objects::object_path(&restored_root, &blob).unwrap();
    std::fs::set_permissions(&damaged, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(&damaged, b"tampered").unwrap();
    assert_eq!(
        verify(&restored_root).unwrap_err(),
        Error("research_object_digest_mismatch")
    );
}

#[test]
fn a_variant_is_reserved_once_per_key_within_the_day() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    assert_eq!(
        store.reserve_variant("v1", day(), &limits(1), 1).unwrap(),
        Ok(true)
    );
    assert_eq!(
        store.reserve_variant("v1", day(), &limits(1), 2).unwrap(),
        Ok(false)
    );
    assert_eq!(
        store.reserve_variant("v2", day(), &limits(1), 3).unwrap(),
        Err("day_variants_exhausted")
    );
    assert_eq!(store.day_spend(day()).unwrap().variants, 1);
}
