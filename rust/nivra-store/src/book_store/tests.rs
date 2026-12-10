use super::*;
use nivra_core::book::{Availability, CashKind, ExitReason, PositionEvent};
use nivra_core::finance::CostClass;

const CAPITAL: i64 = 100_000_000;

fn costs() -> CostStack {
    let mut stack: CostStack =
        serde_json::from_str(include_str!("../../../../fixtures/paper-costs.json")).unwrap();
    let equity = stack.stt[&CostClass::Equity];
    stack.stt.insert(CostClass::Option, equity);
    stack
}

fn day(n: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, n).unwrap()
}

fn capitals() -> BTreeMap<SleeveId, i64> {
    SleeveId::ALL.iter().map(|id| (*id, CAPITAL)).collect()
}

fn open(dir: &tempfile::TempDir) -> BookStore {
    BookStore::create_or_open(
        &dir.path().join("paper.sqlite"),
        "paper-1",
        &capitals(),
        day(1),
        0,
    )
    .unwrap()
}

fn fill(order_id: &str, sleeve: SleeveId, side: FillSide, units: u64, session: NaiveDate) -> Fill {
    let options = sleeve == SleeveId::Options;
    Fill {
        order_id: order_id.into(),
        sleeve,
        product: sleeve.entry_product(),
        symbol: if options { "NIFTY-CE" } else { "INFY" }.into(),
        class: if options {
            CostClass::Option
        } else {
            CostClass::Equity
        },
        side,
        units,
        price_paise: 10_000,
        session,
        at_ms: 1,
    }
}

fn sell(reason: ExitReason, settles_on: NaiveDate) -> FillSide {
    FillSide::Sell {
        proceeds: Availability::BuyOnly { settles_on },
        reason,
    }
}

#[test]
fn fills_round_trip_once_per_order_and_keep_same_symbol_lots_apart() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir);
    let costs = costs();
    let mis = fill("m1", SleeveId::CashIntraday, FillSide::Buy, 100, day(1));
    let cnc = fill("c1", SleeveId::CashSwing, FillSide::Buy, 100, day(1));
    let first = store.record_fill(&mis, &costs).unwrap();
    assert_eq!((first.fee_paise, first.duplicate), (69, false));
    assert_eq!(store.record_fill(&cnc, &costs).unwrap().fee_paise, 1069);
    // A retried order is a no-op; a different fill under its id is refused.
    let again = store.record_fill(&mis, &costs).unwrap();
    assert_eq!((again.seq, again.duplicate), (first.seq, true));
    let changed = Fill {
        units: 1,
        ..mis.clone()
    };
    assert_eq!(
        store.record_fill(&changed, &costs),
        Err(Error("order_id_conflict"))
    );
    // Insufficient cash leaves no trace.
    let huge = fill(
        "m2",
        SleeveId::CashIntraday,
        FillSide::Buy,
        1_000_000,
        day(1),
    );
    assert_eq!(
        store.record_fill(&huge, &costs),
        Err(Error("sleeve_cash_insufficient"))
    );
    let book = store.load().unwrap();
    for sleeve in [SleeveId::CashIntraday, SleeveId::CashSwing] {
        assert_eq!(book.sleeve(sleeve).positions.len(), 1, "one lot per sleeve");
        assert_eq!(book.sleeve(sleeve).intraday_units("INFY"), 100);
    }
    assert_eq!(
        book.sleeve(SleeveId::CashIntraday).cash.total(),
        CAPITAL - 1_000_000 - 69
    );
    assert_eq!(
        book.sleeve(SleeveId::CashSwing).cash.total(),
        CAPITAL - 1_000_000 - 1069
    );
    assert_eq!(store.reconcile_full(), Ok(()));
    drop(store);
    // Reopening keeps the book and refuses a different identity.
    let path = dir.path().join("paper.sqlite");
    let reopened = BookStore::create_or_open(&path, "paper-1", &capitals(), day(9), 5).unwrap();
    assert_eq!(reopened.load().unwrap(), book);
    assert!(matches!(
        BookStore::create_or_open(&path, "paper-2", &capitals(), day(1), 0),
        Err(Error("book_id_mismatch"))
    ));
    let mut other = capitals();
    other.insert(SleeveId::Options, 1);
    assert!(matches!(
        BookStore::create_or_open(&path, "paper-1", &other, day(1), 0),
        Err(Error("sleeve_capital_mismatch"))
    ));
}

#[test]
fn strict_schema_refuses_rows_the_ledger_forbids() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir);
    let refused = [
        "INSERT INTO risk_latch (scope, kind, session, latched_ms, reason)
         VALUES ('cash_swing', 'daily_loss', '2026-12-01', 1, 'x')",
        "INSERT INTO risk_latch (scope, kind, latched_ms, reason)
         VALUES ('book', 'daily_loss', 1, 'x')",
        "INSERT INTO risk_latch (scope, kind, session, latched_ms, reason)
         VALUES ('book', 'operator', '2026-12-01', 1, 'x')",
        "INSERT INTO positions (sleeve, product, symbol, units, cost_paise, day_units,
             opened_session) VALUES ('options', 'cnc', 'X', 1, 1, 0, '2026-12-01')",
        "INSERT INTO positions (sleeve, product, symbol, units, cost_paise, day_units,
             opened_session) VALUES ('cash_intraday', 'nrml', 'X', 1, 1, 0, '2026-12-01')",
        "INSERT INTO positions (sleeve, product, symbol, units, cost_paise, day_units,
             opened_session) VALUES ('cash_swing', 'cnc', 'X', 1, 1, 2, '2026-12-01')",
        "INSERT INTO positions (sleeve, product, symbol, units, cost_paise, day_units,
             opened_session) VALUES ('cash_swing', 'cnc', 'X', 'one', 1, 0, '2026-12-01')",
        "INSERT INTO sleeve_cash (sleeve, availability, paise) VALUES ('options', 'buy_only', 5)",
        "UPDATE sleeve_cash SET paise = -1 WHERE sleeve = 'options'",
        "INSERT INTO sleeve_cash (sleeve, availability, paise) VALUES ('options', 'settled', 5)",
        "INSERT INTO cash_ledger (seq, sleeve, kind, availability, settles_on, delta_paise, at_ms)
         VALUES (1, 'options', 'sale', 'settled', '2026-12-02', 5, 1)",
        "INSERT INTO sleeve_authority (sleeve, state, generation, updated_ms)
         VALUES ('cash_swing', 'idle', 0, 0)",
        "UPDATE sleeve_authority SET state = 'active'",
    ];
    for sql in refused {
        let error = store.db.execute(sql, []).unwrap_err();
        assert_eq!(Error::from(error), Error("book_store_constraint"), "{sql}");
    }
    let latch = RiskLatch {
        scope: RiskScope::Sleeve(SleeveId::CashSwing),
        kind: LatchKind::DailyLoss,
        session: Some(day(1)),
        latched_ms: 1,
        reason: "x".into(),
    };
    assert_eq!(
        store.upsert_latch(&latch),
        Err(Error("swing_daily_loss_latch_forbidden"))
    );
    let latch = RiskLatch {
        scope: RiskScope::Sleeve(SleeveId::Options),
        ..latch
    };
    store.upsert_latch(&latch).unwrap();
    assert_eq!(
        store
            .load()
            .unwrap()
            .risk()
            .can_buy(SleeveId::Options, day(1)),
        Err("sleeve_risk_latched")
    );
    assert!(
        store
            .clear_latch(latch.scope, latch.kind, latch.session)
            .unwrap()
    );
    assert!(
        !store
            .clear_latch(latch.scope, latch.kind, latch.session)
            .unwrap()
    );
}

#[test]
fn events_marks_latency_and_swing_plans_persist() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir);
    let costs = costs();
    store
        .record_fill(
            &fill("m1", SleeveId::CashIntraday, FillSide::Buy, 10, day(1)),
            &costs,
        )
        .unwrap();
    let convert = EventRecord {
        event_id: "conv-1".into(),
        sleeve: SleeveId::CashIntraday,
        session: day(1),
        at_ms: 2,
        event: PositionEvent::ProductConversion {
            symbol: "INFY".into(),
            from: Product::Mis,
            to: Product::Cnc,
            units: 10,
        },
    };
    assert!(!store.record_position_event(&convert).unwrap().duplicate);
    assert!(store.record_position_event(&convert).unwrap().duplicate);
    let conflicting = EventRecord {
        at_ms: 3,
        ..convert.clone()
    };
    assert_eq!(
        store.record_position_event(&conflicting),
        Err(Error("event_id_conflict"))
    );
    let marks = [
        MarkUpdate {
            sleeve: SleeveId::CashIntraday,
            product: Product::Cnc,
            symbol: "INFY".into(),
            mark: Mark {
                paise: 10_100,
                ms: 9,
            },
        },
        MarkUpdate {
            sleeve: SleeveId::CashIntraday,
            product: Product::Mis,
            symbol: "INFY".into(),
            mark: Mark {
                paise: 10_100,
                ms: 9,
            },
        },
    ];
    assert_eq!(
        store.checkpoint_marks(&marks).unwrap(),
        1,
        "only the open lot"
    );
    let book = store.load().unwrap();
    let lot = &book.sleeve(SleeveId::CashIntraday).positions[&(Product::Cnc, "INFY".to_string())];
    assert_eq!(
        (lot.units, lot.day_units, lot.mark),
        (10, 10, Some(marks[0].mark))
    );
    assert_eq!(store.reconcile_full(), Ok(()), "marks are not ledger state");
    use nivra_core::latency::{Histogram, Summary, bucket};
    assert_eq!(
        (
            bucket(0),
            bucket(1),
            bucket(1023),
            bucket(1024),
            bucket(u64::MAX)
        ),
        (0, 1, 10, 11, 24),
        "log2 µs buckets; the top bucket is open-ended"
    );
    let mut pass = Histogram::default();
    for micros in [3, 700, 700] {
        pass.record(micros);
    }
    // Two flushes add up; a reload reads the same histogram back.
    let counts = pass.buckets().collect::<BTreeMap<_, _>>();
    store.record_latency_buckets("fill", &counts).unwrap();
    store.record_latency_buckets("fill", &counts).unwrap();
    let stored = store.latency("fill").unwrap();
    assert_eq!(stored, BTreeMap::from([(2, 2), (10, 4)]));
    let mut reloaded = Histogram::from_buckets(stored);
    for _ in 0..94 {
        reloaded.record(40);
    }
    reloaded.record(9_000_000_000);
    // 101 samples: 2 at 3 µs, 94 at 40 µs, 4 at 700 µs, 1 above the top bucket.
    assert_eq!(
        reloaded.summary(),
        Summary {
            samples: 101,
            p50_us: Some(63),
            p95_us: Some(63),
            p99_us: Some(1023),
            max_us: Some((1 << 24) - 1),
        }
    );
    assert_eq!(Histogram::default().summary().p99_us, None);
    let plan = SwingPlan {
        plan_id: "p1".into(),
        symbol: "INFY".into(),
        units: 5,
        entry_paise: 10_000,
        stop_paise: 9_500,
        target_paise: 11_000,
        valid_until: day(5),
    };
    store.upsert_swing_plan(&plan, 1).unwrap();
    store
        .upsert_swing_plan(
            &SwingPlan {
                units: 6,
                ..plan.clone()
            },
            2,
        )
        .unwrap();
    store
        .update_swing_order_state("p1", SwingOrderState::Entered, 3)
        .unwrap();
    store
        .update_swing_order_state("p1", SwingOrderState::Entered, 4)
        .unwrap();
    assert_eq!(
        store.upsert_swing_plan(&plan, 5),
        Err(Error("swing_plan_locked"))
    );
    assert_eq!(
        store.update_swing_order_state("p1", SwingOrderState::Pending, 6),
        Err(Error("swing_order_transition_invalid"))
    );
    let orders = store.swing_orders().unwrap();
    assert_eq!(
        (orders[0].plan.units, orders[0].state, orders[0].updated_ms),
        (6, SwingOrderState::Entered, 3)
    );
    let crossed = SwingPlan {
        stop_paise: 12_000,
        ..plan
    };
    assert_eq!(
        store.upsert_swing_plan(&crossed, 7),
        Err(Error("swing_plan_prices_invalid"))
    );
}

#[test]
fn rollover_settles_once_applies_actions_and_snapshots() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir);
    let costs = costs();
    let schedule = SlotSchedule::NSE;
    let swing = fill("c1", SleeveId::CashSwing, FillSide::Buy, 10, day(1));
    store.record_fill(&swing, &costs).unwrap();
    store
        .record_fill(
            &Fill {
                order_id: "c2".into(),
                units: 4,
                side: sell(ExitReason::Target, day(2)),
                ..swing.clone()
            },
            &costs,
        )
        .unwrap();
    let mis = fill("m1", SleeveId::CashIntraday, FillSide::Buy, 1, day(1));
    store.record_fill(&mis, &costs).unwrap();
    store.advance_options(&schedule, 9 * 60 + 20, 10).unwrap();
    let option = fill("o1", SleeveId::Options, FillSide::Buy, 75, day(1));
    store.record_fill(&option, &costs).unwrap();
    let split = [CorporateAction {
        action_id: "split-infy".into(),
        event: PositionEvent::Split {
            symbol: "INFY".into(),
            from_units: 1,
            to_units: 2,
        },
    }];
    assert_eq!(
        store.rollover(day(1), day(2), &split, 20),
        Err(Error("rollover_mis_open"))
    );
    let square_off = Fill {
        order_id: "m2".into(),
        side: sell(ExitReason::MisSquareOff, day(2)),
        ..mis
    };
    store.record_fill(&square_off, &costs).unwrap();
    assert_eq!(
        store.rollover(day(1), day(2), &split, 20),
        Err(Error("rollover_options_open"))
    );
    // Past the cutoff the open option is stuck, and the sleeve latches.
    let change = store
        .advance_options(&schedule, schedule.cutoff(), 17)
        .unwrap();
    assert!(change.became_stuck());
    assert_eq!(
        store.rollover(day(1), day(2), &split, 20),
        Err(Error("rollover_session_open"))
    );
    store.close_session(day(1), 18).unwrap();
    assert_eq!(
        store.record_fill(
            &fill("m9", SleeveId::CashIntraday, FillSide::Buy, 1, day(1)),
            &costs
        ),
        Err(Error("session_closed"))
    );
    let outcome = store.rollover(day(1), day(2), &split, 20).unwrap();
    assert!(!outcome.replayed);
    assert!(outcome.settled_paise > 0);
    assert_eq!(outcome.events, 1, "only the sleeve holding INFY");
    let again = store.rollover(day(1), day(2), &split, 21).unwrap();
    assert_eq!(
        again,
        RolloverOutcome {
            replayed: true,
            ..outcome
        }
    );
    assert_eq!(
        store.rollover(day(1), day(3), &[], 22),
        Err(Error("rollover_target_mismatch"))
    );
    let book = store.load().unwrap();
    assert_eq!(book.session(), day(2));
    assert_eq!(book.authority(), OptionsAuthority::Idle { generation: 2 });
    let lot = &book.sleeve(SleeveId::CashSwing).positions[&(Product::Cnc, "INFY".to_string())];
    assert_eq!((lot.units, lot.day_units), (12, 0));
    for (_, sleeve) in book.sleeves() {
        assert!(
            sleeve.cash.buy_only_paise.is_empty(),
            "T+1 proceeds settled"
        );
    }
    assert!(book.risk().has(
        RiskScope::Sleeve(SleeveId::Options),
        LatchKind::StuckPosition
    ));
    assert_eq!(store.reconcile_full(), Ok(()));
    // The archive copy is a whole, reconcilable book.
    let archive = dir.path().join("paper-2026-12-01.sqlite");
    store.snapshot_to(&archive).unwrap();
    assert_eq!(store.snapshot_to(&archive), Err(Error("snapshot_exists")));
    let copy = BookStore::create_or_open(&archive, "paper-1", &capitals(), day(1), 0).unwrap();
    assert_eq!(copy.load().unwrap(), book);
    assert_eq!(copy.reconcile_full(), Ok(()));
    // One paisa moved behind the ledger's back fails reconciliation.
    store
        .db
        .execute(
            "UPDATE sleeve_cash SET paise = paise + 1 WHERE sleeve = 'cash_swing'",
            [],
        )
        .unwrap();
    assert_eq!(
        store.reconcile_full(),
        Err(Error("reconcile_cash_mismatch"))
    );
    let kinds: i64 = store
        .db
        .query_row(
            "SELECT count(*) FROM cash_ledger WHERE kind = ?1",
            [CashKind::Settle.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(kinds >= 2);
}
