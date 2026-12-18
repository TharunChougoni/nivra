use super::*;
use crate::research_memory::Store;
use chrono::NaiveDate;
use serde_json::json;
const ARENA: ArenaId = ArenaId::CashSwing;
fn day(n: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 1, n).unwrap()
}
fn spec() -> PartitionSpec {
    PartitionSpec {
        arena: ARENA,
        explore: DateRange {
            from: day(1),
            to: day(5),
        },
        validate: vec![DateRange {
            from: day(6),
            to: day(9),
        }],
        instrument_split: None,
        look_budget: 3,
        release_refs: vec![],
        costs_sha256: "cost".into(),
        gate_version: 1,
    }
}
fn store() -> Result<ArenaStore> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(include_str!("../research_memory/schema.sql"))?;
    db.execute("INSERT INTO lease VALUES('coordinator','a',1,3,100)", [])?;
    ArenaStore::new(db)
}
fn count(db: &Connection, sql: &str) -> i64 {
    db.query_row(sql, [], |r| r.get(0)).unwrap()
}
fn freeze(s: &ArenaStore, name: &str) -> Result<i64> {
    s.freeze_candidate(&Candidate {
        arena: ARENA,
        source_path: "a",
        source_sha256: name,
        params_sha256: "p",
        parent_id: None,
        idea_id: None,
        family_hint: Some(name),
        frozen_ms: 1,
    })
}
/// A campaign-era record (schema 6) opens into the arena protocol: a
/// snapshot is kept first, trial counts and exposures are imported, and the
/// legacy tables are gone.
#[test]
fn a_campaign_record_upgrades_with_a_snapshot_and_is_repeatable() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("research.sqlite");
    {
        let db = Connection::open(&file)?;
        db.execute_batch("PRAGMA journal_mode=WAL;
 CREATE TABLE campaign(id INTEGER PRIMARY KEY, development_from TEXT, development_to TEXT, validation_from TEXT,
   validation_to TEXT, holdout_from TEXT, holdout_to TEXT, created_at_ms INTEGER NOT NULL);
 CREATE TABLE idea(id INTEGER PRIMARY KEY);
 CREATE TABLE experiment(id INTEGER PRIMARY KEY);
 CREATE TABLE research_funnel(night TEXT PRIMARY KEY, minute_backtests INTEGER, option_backtests INTEGER);
 CREATE TABLE strategy_shadow_window(id INTEGER PRIMARY KEY);
 CREATE TABLE finding(id INTEGER PRIMARY KEY, idea_id INTEGER, experiment_id INTEGER, kind TEXT NOT NULL,
   claim TEXT NOT NULL, scope TEXT NOT NULL, counterevidence TEXT NOT NULL, next_test TEXT NOT NULL,
   evidence_digest TEXT, created_at_ms INTEGER NOT NULL);
 CREATE TABLE lease(name TEXT PRIMARY KEY, owner TEXT NOT NULL, pid INTEGER NOT NULL, generation INTEGER NOT NULL,
   expires_at_ms INTEGER NOT NULL);
 CREATE TABLE desk_decision(id INTEGER PRIMARY KEY AUTOINCREMENT, session TEXT NOT NULL, sleeve TEXT NOT NULL,
   slot TEXT, job_id INTEGER, turn_id TEXT NOT NULL, trigger TEXT NOT NULL, menu_sha256 TEXT, choice TEXT,
   rationale TEXT NOT NULL, expected_outcome TEXT, generation INTEGER NOT NULL, valid_until_ms INTEGER NOT NULL,
   state TEXT NOT NULL, refusal TEXT, created_ms INTEGER NOT NULL, settled_ms INTEGER);
 INSERT INTO campaign VALUES(1,'2016-01-01','2020-01-01','2021-01-01','2022-01-01','2023-01-01','2026-01-01',1);
 INSERT INTO experiment(id) VALUES(1);
 INSERT INTO research_funnel VALUES('2026-01-01',11,7);
 INSERT INTO finding VALUES(9,NULL,1,'negative','c','s','x','n',NULL,1);
 INSERT INTO lease VALUES('coordinator','a',1,3,100);
 PRAGMA user_version=6;")?;
    }
    std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    let db = Store::open(dir.path())?.into_connection();
    let backup = Connection::open(dir.path().join("research.sqlite.pre-arena"))?;
    assert_eq!(count(&backup, "SELECT count(*) FROM experiment"), 1);
    assert_eq!(count(&db, "SELECT count(*) FROM arena"), 5);
    assert_eq!(
        count(
            &db,
            "SELECT lifetime_trials FROM arena WHERE id='cash_swing'"
        ),
        1
    );
    assert_eq!(
        count(
            &db,
            "SELECT lifetime_trials FROM arena WHERE id='cash_intraday'"
        ),
        11
    );
    assert_eq!(
        count(&db, "SELECT count(*) FROM arena WHERE lifetime_trials=7"),
        3
    );
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM data_exposure WHERE from_day='2017-01-01'"
        ),
        3
    );
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM data_exposure WHERE from_day='2023-01-01'"
        ),
        1
    );
    for table in [
        "campaign",
        "experiment",
        "research_funnel",
        "strategy_shadow_window",
    ] {
        assert_eq!(
            count(
                &db,
                &format!("SELECT count(*) FROM sqlite_schema WHERE name='{table}'")
            ),
            0,
            "{table} is dropped"
        );
    }
    assert_eq!(count(&db, "SELECT count(*) FROM finding WHERE id=9"), 1);
    let migrated = ArenaStore::new(db)?;
    assert!(migrated.was_exposed(ArenaId::OptionsOpen, spec().validate[0])?);
    let reopened = Store::open(dir.path())?.into_connection();
    assert_eq!(count(&reopened, "SELECT generation FROM lease"), 3);
    assert_eq!(
        count(
            &reopened,
            "SELECT lifetime_trials FROM arena WHERE id='cash_intraday'"
        ),
        11
    );
    assert_eq!(
        count(&reopened, "SELECT count(*) FROM pragma_foreign_key_check"),
        0
    );
    Ok(())
}
fn pass() -> GateResult {
    GateResult {
        passed: true,
        reason: "passed",
        diagnostics: json!({}),
    }
}
fn score(s: &mut ArenaStore, key: EvaluationKey<'_>) -> Result<()> {
    let grant = TierGrant::explore(key);
    s.reserve_evaluation(&grant, 2)?;
    s.score_evaluation(
        &grant,
        &Score {
            net_pnl: Amount::from_integer(12),
            sharpe: Some(1.),
            max_drawdown_bps: 1,
            trades: 20,
            evidence_blob: "blob",
            result: &pass(),
        },
        3,
    )
}
#[test]
fn lease_fencing_exposures_family_limits_and_rollover() -> Result<()> {
    let mut s = store()?;
    let partition_id = s.roll_partition(&spec(), "start", 1)?;
    let a = EvaluationKey {
        candidate_id: freeze(&s, "a")?,
        partition_id,
        engine_sha256: "e",
        lease_generation: 3,
    };
    let b = EvaluationKey {
        candidate_id: freeze(&s, "b")?,
        ..a
    };
    let g = Gates::default();
    assert!(s.authorize_validate(a, &g, 2).is_err());
    assert!(
        s.reserve_evaluation(
            &TierGrant::explore(EvaluationKey {
                lease_generation: 2,
                ..a
            }),
            2
        )
        .is_err()
    );
    assert!(s.reserve_evaluation(&TierGrant::explore(a), 100).is_err());
    score(&mut s, a)?;
    score(&mut s, b)?;
    assert!(s.reserve_evaluation(&TierGrant::explore(a), 3).is_err());
    let rows = vec![(day(1), 1.), (day(2), 2.)];
    let ledger = s.cluster_ledger(
        a,
        &[(a.candidate_id, rows.clone()), (b.candidate_id, rows)],
        4,
    )?;
    assert_eq!((ledger.lifetime_trials, ledger.effective_trials), (2, 1.));
    let grant = s.authorize_validate(a, &g, 5)?;
    let other = s.authorize_validate(b, &g, 5)?;
    assert!(s.record_exposure(&grant, 5).is_err());
    assert_eq!(
        count(
            &s.db,
            "SELECT count(*) FROM data_exposure WHERE tier='validate'"
        ),
        0
    );
    s.reserve_evaluation(&grant, 6)?;
    assert_eq!(
        s.reserve_evaluation(&other, 6),
        Err(Error("family_look_limit"))
    );
    assert_eq!(
        count(
            &s.db,
            "SELECT count(*) FROM data_exposure WHERE tier='validate'"
        ),
        1
    );
    s.db.execute_batch(
        "CREATE TRIGGER fail_look BEFORE INSERT ON look BEGIN SELECT RAISE(ABORT,'failed'); END;",
    )?;
    let gate = pass();
    let validation = Score {
        net_pnl: Amount::from_integer(12),
        sharpe: Some(1.),
        max_drawdown_bps: 1,
        trades: 20,
        evidence_blob: "blob",
        result: &gate,
    };
    assert!(s.score_evaluation(&grant, &validation, 7).is_err());
    assert_eq!(s.queued_validations()?.len(), 1);
    s.db.execute_batch("DROP TRIGGER fail_look")?;
    s.score_evaluation(&grant, &validation, 7)?;
    assert!(s.look(partition_id, a.candidate_id)?.unwrap().passed);
    assert_eq!(
        s.invalidate_validation(&grant, "failed", 8),
        Err(Error("look_already_used"))
    );
    assert_eq!(count(&s.db, "SELECT looks_used FROM partition"), 1);
    let next = s.roll_partition(&spec(), "new", 9)?;
    assert!(s.reserve_evaluation(&TierGrant::explore(a), 10).is_err());
    s.reserve_evaluation(
        &TierGrant::explore(EvaluationKey {
            partition_id: next,
            ..a
        }),
        10,
    )?;
    assert_eq!(
        count(
            &s.db,
            "SELECT lifetime_trials FROM arena WHERE id='cash_swing'"
        ),
        2
    );
    assert_eq!(
        count(
            &s.db,
            "SELECT CAST(prior_effective_trials AS INTEGER) FROM arena WHERE id='cash_swing'"
        ),
        1
    );
    Ok(())
}
#[test]
fn last_validation_slot_is_claimed_before_read_and_rolls_back_on_error() -> Result<()> {
    let mut s = store()?;
    let partition_id = s.roll_partition(
        &PartitionSpec {
            look_budget: 1,
            ..spec()
        },
        "start",
        1,
    )?;
    let a = EvaluationKey {
        candidate_id: freeze(&s, "a")?,
        partition_id,
        engine_sha256: "e",
        lease_generation: 3,
    };
    let b = EvaluationKey {
        candidate_id: freeze(&s, "b")?,
        ..a
    };
    score(&mut s, a)?;
    score(&mut s, b)?;
    s.cluster_ledger(a, &[(a.candidate_id, vec![]), (b.candidate_id, vec![])], 4)?;
    let gates = Gates {
        max_family_look_share: 1.,
        ..Default::default()
    };
    let grant = s.authorize_validate(a, &gates, 5)?;
    let other = s.authorize_validate(b, &gates, 5)?;
    s.db.execute_batch("CREATE TRIGGER fail_exposure BEFORE INSERT ON data_exposure BEGIN SELECT RAISE(ABORT,'failed'); END;")?;
    assert!(s.reserve_evaluation(&grant, 6).is_err());
    assert_eq!(s.research_progress()?, (2, 0));
    s.db.execute_batch("DROP TRIGGER fail_exposure")?;
    s.reserve_evaluation(&grant, 6)?;
    assert_eq!(
        s.reserve_evaluation(&other, 6),
        Err(Error("look_budget_exhausted"))
    );
    assert_eq!(s.research_progress()?, (2, 1));
    s.invalidate_validation(&grant, "failed", 7)?;
    assert_eq!(s.research_progress()?, (2, 1));
    assert!(!s.look(partition_id, a.candidate_id)?.unwrap().passed);
    assert_eq!(
        s.reserve_evaluation(&other, 8),
        Err(Error("look_budget_exhausted"))
    );
    Ok(())
}
#[test]
fn registration_survives_reopen_and_terminal_versions_stay_closed() -> Result<()> {
    let mut s = store()?;
    let id = freeze(&s, "v")?;
    let mut p = Promotion {
        arena: ARENA,
        candidate_id: id,
        strategy_id: "strategy".into(),
        state: PromotionState::Forward,
        reason: "pass".into(),
        expected_daily_net: Amount::ZERO,
        expected_sd: Amount::from_integer(1),
        since_ms: 1,
        updated_ms: 1,
    };
    assert_eq!(
        s.upsert_promotion(&p),
        Err(Error("promotion_validation_required"))
    );
    let partition_id = s.roll_partition(&spec(), "start", 1)?;
    let key = EvaluationKey {
        candidate_id: id,
        partition_id,
        engine_sha256: "e",
        lease_generation: 3,
    };
    score(&mut s, key)?;
    s.cluster_ledger(key, &[(id, vec![])], 4)?;
    let grant = s.authorize_validate(key, &Gates::default(), 5)?;
    s.reserve_evaluation(&grant, 6)?;
    s.score_evaluation(
        &grant,
        &Score {
            net_pnl: Amount::from_integer(12),
            sharpe: Some(1.),
            max_drawdown_bps: 1,
            trades: 20,
            evidence_blob: "blob",
            result: &pass(),
        },
        7,
    )?;
    s.upsert_promotion(&p)?;
    let mut s = ArenaStore::new(s.into_connection())?;
    assert_eq!(s.pending_library_registrations()?.len(), 1);
    assert_eq!(s.forward_capacity_count(ARENA)?, 1);
    s.mark_registered_in_library(id, 2)?;
    assert!(s.pending_library_registrations()?.is_empty());
    let row = ForwardSessionRow {
        session: day(1),
        protocol_sha256: "a".into(),
        net_pnl: Amount::from_integer(-1),
        max_drawdown_bps: 2,
        trades: 1,
        failures: 0,
        refusals: 0,
    };
    s.record_forward_row(id, &row, None, 3)?;
    assert!(s.record_forward_row(id, &row, None, 4).is_err());
    assert_eq!(s.forward_rows_for_candidate(id)?, vec![row]);
    p.updated_ms = 5;
    p.state = PromotionState::Demoted;
    s.upsert_promotion(&p)?;
    assert_eq!(s.forward_capacity_count(ARENA)?, 0);
    p.state = PromotionState::Eligible;
    assert!(s.upsert_promotion(&p).is_err());
    Ok(())
}
#[test]
fn planning_records_round_trip_and_events_are_permanent() -> Result<()> {
    let s = store()?;
    let mut d = ResearchDay {
        night: ResearchNight {
            night_id: day(1),
            kind: NightKind::NonSession,
            open_ms: 1,
            close_ms: 4,
        },
        quotas: [ArenaQuota::default(); 5],
        plan_state: None,
        plan_blob: None,
        replans: 0,
        stop_reason: None,
        counters: json!({}),
        updated_ms: 1,
    };
    s.upsert_day(&d)?;
    d.replans = 1;
    s.upsert_day(&d)?;
    assert_eq!(s.day(day(1))?.unwrap().replans, 1);
    let id = s.create_idea(&ArenaIdea {
        night_id: Some(day(1)),
        arena: ARENA,
        path: None,
        family_hint: None,
        move_kind: ResearchMove::NewFamily,
        hypothesis: "h".into(),
        falsifier: "f".into(),
        parent_candidate: None,
        grid: Some(json!([1, 2])),
        max_variants: Some(2),
        status: IdeaStatus::Open,
        note: None,
        created_ms: 1,
        updated_ms: 1,
    })?;
    s.update_idea(id, IdeaStatus::Testing, None, 2)?;
    assert_eq!(s.idea(id)?.unwrap().status, IdeaStatus::Testing);
    s.append_event(&ResearchEvent {
        night_id: Some(day(1)),
        arena: Some(ARENA),
        entity_kind: "idea",
        entity_id: "1",
        event_kind: "testing",
        reason: None,
        body: None,
        at_ms: 2,
    })?;
    assert!(s.db.execute("DELETE FROM research_event", []).is_err());
    assert!(s.delete_idea(id)?);
    assert!(s.delete_day(day(1))?);
    Ok(())
}
