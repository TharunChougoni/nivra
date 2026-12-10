use super::*;
use crate::finance::{CostClass, CostStack};
use chrono::NaiveDate;
use std::collections::BTreeMap;

/// The shipped cash stack, with the equity STT table standing in for an
/// option table so one stack can price every sleeve in these tests.
fn costs() -> CostStack {
    let mut stack: CostStack =
        serde_json::from_str(include_str!("../../../../fixtures/paper-costs.json")).unwrap();
    let equity = stack.stt[&CostClass::Equity];
    stack.stt.insert(CostClass::Option, equity);
    stack
}

/// Whole rupees in paise.
const fn rs(rupees: i64) -> i64 {
    rupees * 100
}

fn day(n: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, n).unwrap()
}

fn book(session: NaiveDate) -> BookState {
    let capitals = SleeveId::ALL
        .iter()
        .map(|id| (*id, rs(1_000_000)))
        .collect::<BTreeMap<_, _>>();
    BookState::open(session, &capitals).unwrap().0
}

fn fill(
    id: &str,
    sleeve: SleeveId,
    product: Product,
    side: FillSide,
    units: u64,
    price: i64,
) -> Fill {
    Fill {
        order_id: id.into(),
        sleeve,
        product,
        symbol: if sleeve == SleeveId::Options {
            "NIFTY-CE".into()
        } else {
            "INFY".into()
        },
        class: if sleeve == SleeveId::Options {
            CostClass::Option
        } else {
            CostClass::Equity
        },
        side,
        units,
        price_paise: price,
        session: day(1),
        at_ms: 1,
    }
}

fn sell(reason: ExitReason, proceeds: Availability) -> FillSide {
    FillSide::Sell { proceeds, reason }
}

#[test]
fn sleeves_hold_their_products_and_latches_block_only_buys_in_scope() {
    for sleeve in SleeveId::ALL {
        assert_eq!(sleeve.as_str().parse::<SleeveId>(), Ok(sleeve));
        assert!(sleeve.holds(sleeve.entry_product()));
    }
    for name in ["mis", "cnc", "nrml"] {
        assert_eq!(name.parse::<Product>().unwrap().as_str(), name);
    }
    assert_eq!(
        "swing".parse::<SleeveId>(),
        Err(BookError("sleeve_unknown"))
    );
    assert!(Product::Mis.is_intraday_buy() && !Product::Cnc.is_intraday_buy());
    assert!(SleeveId::CashIntraday.holds(Product::Cnc));
    assert!(!SleeveId::CashSwing.holds(Product::Mis) && !SleeveId::Options.holds(Product::Cnc));
    assert!(!SleeveId::CashSwing.allows_daily_loss_latch());
    assert!(SleeveId::Options.allows_daily_loss_latch());
    assert_eq!(SleeveId::Options.segment(), crate::market::Segment::NseFo);
    for reason in ExitReason::ALL {
        assert_eq!(reason.as_str().parse::<ExitReason>(), Ok(reason));
    }
    let latch = |scope, kind, session| RiskLatch::new(scope, kind, session, 1, "test".into());
    let swing = RiskScope::Sleeve(SleeveId::CashSwing);
    assert_eq!(
        latch(swing, LatchKind::DailyLoss, Some(day(1))),
        Err(BookError("swing_daily_loss_latch_forbidden"))
    );
    assert_eq!(
        latch(RiskScope::Book, LatchKind::DailyLoss, None),
        Err(BookError("latch_session_invalid"))
    );
    assert_eq!(
        latch(RiskScope::Book, LatchKind::Operator, Some(day(1))),
        Err(BookError("latch_session_invalid"))
    );
    let mut state = book(day(1));
    let options = RiskScope::Sleeve(SleeveId::Options);
    state
        .risk_mut()
        .latch(latch(options, LatchKind::DailyLoss, Some(day(1))).unwrap())
        .unwrap();
    let risk = state.risk();
    assert_eq!(
        risk.can_buy(SleeveId::Options, day(1)),
        Err("sleeve_risk_latched")
    );
    assert_eq!(risk.can_buy(SleeveId::CashIntraday, day(1)), Ok(()));
    assert_eq!(
        risk.can_buy(SleeveId::Options, day(2)),
        Ok(()),
        "daily loss lapses"
    );
    state
        .risk_mut()
        .latch(latch(RiskScope::Book, LatchKind::Drawdown, None).unwrap())
        .unwrap();
    for sleeve in SleeveId::ALL {
        assert_eq!(
            state.risk().can_buy(sleeve, day(9)),
            Err("book_risk_latched")
        );
    }
    // A latched book still sells: the ledger never consults latches.
    let costs = costs();
    let buy = fill(
        "b",
        SleeveId::CashSwing,
        Product::Cnc,
        FillSide::Buy,
        10,
        rs(100),
    );
    let mut open = book(day(1));
    open.apply_fill(&buy, &costs).unwrap();
    *open.risk_mut() = state.risk().clone();
    let exit = Fill {
        order_id: "s".into(),
        side: sell(
            ExitReason::Stop,
            Availability::BuyOnly { settles_on: day(2) },
        ),
        ..buy
    };
    open.apply_fill(&exit, &costs).unwrap();
    assert!(open.sleeve(SleeveId::CashSwing).is_flat());
    assert!(
        open.risk_mut()
            .clear((RiskScope::Book, LatchKind::Drawdown, None))
            .is_some()
    );
}

#[test]
fn slot_schedule_parses_sorted_windows_only() {
    let nse = SlotSchedule::default();
    let at = |h: u32, m: u32| nse.at(h * 60 + m);
    assert_eq!(at(9, 19), SlotPhase::Closed);
    assert_eq!(at(9, 20), SlotPhase::Entry(SessionSlot::Open));
    assert_eq!(at(10, 30), SlotPhase::Manage(SessionSlot::Open));
    assert_eq!(at(10, 45), SlotPhase::Entry(SessionSlot::Midday));
    assert_eq!(at(14, 55), SlotPhase::Manage(SessionSlot::Afternoon));
    assert_eq!(at(15, 15), SlotPhase::Closed);
    assert_eq!(nse.cutoff(), 15 * 60 + 25);
    assert_eq!(nse.window(SessionSlot::Midday).entry_from, 10 * 60 + 45);
    let text = serde_json::to_string(&nse).unwrap();
    assert_eq!(serde_json::from_str::<SlotSchedule>(&text).unwrap(), nse);
    let mut windows = *nse.windows();
    windows[0].flatten_at = windows[1].entry_from + 1;
    assert_eq!(
        SlotSchedule::new(windows),
        Err(BookError("slot_windows_overlap"))
    );
    let mut windows = *nse.windows();
    windows[1].entry_until = windows[1].entry_from;
    assert_eq!(
        SlotSchedule::new(windows),
        Err(BookError("slot_window_invalid"))
    );
    let mut windows = *nse.windows();
    windows.swap(0, 1);
    assert_eq!(
        SlotSchedule::new(windows),
        Err(BookError("slot_order_invalid"))
    );
    let mut bad = serde_json::to_value(nse).unwrap();
    bad[0]["entry_until"] = 2000.into();
    assert!(serde_json::from_value::<SlotSchedule>(bad).is_err());
}

#[test]
fn options_authority_hands_off_jumps_to_the_live_slot_and_latches_when_stuck() {
    let nse = SlotSchedule::NSE;
    let min = |h: u32, m: u32| h * 60 + m;
    let costs = costs();
    let mut state = book(day(1));
    state.advance_options(&nse, min(9, 0), 0).unwrap();
    assert_eq!(state.authority(), OptionsAuthority::Idle { generation: 0 });
    state.advance_options(&nse, min(9, 20), 1).unwrap();
    let open = OptionsAuthority::Active {
        slot: SessionSlot::Open,
        generation: 1,
    };
    assert_eq!(state.authority(), open);
    assert_eq!(open.may_enter(&nse, min(9, 30)), Some(SessionSlot::Open));
    let buy = fill(
        "o1",
        SleeveId::Options,
        Product::Nrml,
        FillSide::Buy,
        75,
        rs(120),
    );
    state.apply_fill(&buy, &costs).unwrap();
    // Manage window (10:30..10:45): no new entries, stops/targets still manage without forced flatten.
    state.advance_options(&nse, min(10, 30), 2).unwrap();
    assert_eq!(state.authority(), open);
    assert_eq!(open.may_enter(&nse, min(10, 31)), None);
    assert_eq!(open.exit_due(), None);
    // Flatten time reached (10:45), still open: hand off, no entries, forced exit at slot end.
    state.advance_options(&nse, min(10, 45), 3).unwrap();
    let handoff = state.authority();
    assert_eq!(
        handoff,
        OptionsAuthority::Handoff {
            from: SessionSlot::Open,
            since_ms: 3,
            generation: 1
        }
    );
    assert_eq!(handoff.may_enter(&nse, min(10, 46)), None);
    assert_eq!(handoff.exit_due(), Some(ExitReason::SlotEnd));
    // Still open into midday's window: no grant while a lot is open.
    state.advance_options(&nse, min(11, 0), 4).unwrap();
    assert_eq!(state.authority(), handoff);
    let exit = Fill {
        order_id: "o2".into(),
        side: sell(
            ExitReason::SlotEnd,
            Availability::BuyOnly { settles_on: day(2) },
        ),
        ..buy.clone()
    };
    state.apply_fill(&exit, &costs).unwrap();
    // Flat at 11:00: the grant goes to the slot whose window holds now.
    state.advance_options(&nse, min(11, 0), 5).unwrap();
    assert_eq!(
        state.authority(),
        OptionsAuthority::Active {
            slot: SessionSlot::Midday,
            generation: 2
        }
    );
    // Flat in a manage window: idle, keeping the generation.
    state.advance_options(&nse, min(13, 5), 6).unwrap();
    assert_eq!(state.authority(), OptionsAuthority::Idle { generation: 2 });
    state.advance_options(&nse, min(13, 15), 7).unwrap();
    state
        .apply_fill(
            &Fill {
                order_id: "o3".into(),
                ..buy
            },
            &costs,
        )
        .unwrap();
    // Afternoon manage window (14:55..15:15): stays Active with may_enter=None, exit_due=None.
    state.advance_options(&nse, min(14, 55), 8).unwrap();
    assert_eq!(
        state.authority(),
        OptionsAuthority::Active {
            slot: SessionSlot::Afternoon,
            generation: 3
        }
    );
    // Afternoon flatten_at (15:15): enters Handoff so protect() force-exits before cutoff (15:25).
    state.advance_options(&nse, min(15, 15), 9).unwrap();
    assert!(matches!(
        state.authority(),
        OptionsAuthority::Handoff {
            from: SessionSlot::Afternoon,
            ..
        }
    ));
    assert_eq!(
        state.rollover_ready(),
        Err(BookError("rollover_options_open"))
    );
    // Open at the session cutoff (15:25): terminal stuck, and the options sleeve latches.
    let change = state.advance_options(&nse, min(15, 25), 10).unwrap();
    assert!(change.became_stuck());
    assert_eq!(
        state.authority(),
        OptionsAuthority::Stuck {
            since_ms: 10,
            generation: 3
        }
    );
    assert_eq!(
        state.risk().can_buy(SleeveId::Options, day(1)),
        Err("sleeve_risk_latched")
    );
    assert_eq!(state.risk().can_buy(SleeveId::CashSwing, day(1)), Ok(()));
    state.advance_options(&nse, min(9, 30), 11).unwrap();
    assert_eq!(
        state.authority(),
        OptionsAuthority::Stuck {
            since_ms: 10,
            generation: 3
        }
    );
    assert_eq!(state.rollover_ready(), Ok(()));
    state.start_session(day(2)).unwrap();
    assert_eq!(state.authority(), OptionsAuthority::Idle { generation: 4 });
    for authority in [
        handoff,
        OptionsAuthority::Stuck {
            since_ms: 10,
            generation: 3,
        },
        open,
    ] {
        let back = OptionsAuthority::from_parts(
            authority.state_name(),
            authority.slot(),
            authority.since_ms(),
            authority.generation(),
        );
        assert_eq!(back, Ok(authority));
    }
}

#[test]
fn fills_keep_mis_and_cnc_lots_apart_and_settle_their_own_fees() {
    let costs = costs();
    let mut state = book(day(1));
    let mis = fill(
        "m1",
        SleeveId::CashIntraday,
        Product::Mis,
        FillSide::Buy,
        100,
        rs(100),
    );
    let swing = fill(
        "c1",
        SleeveId::CashSwing,
        Product::Cnc,
        FillSide::Buy,
        100,
        rs(100),
    );
    // MIS buy of 10,000: no STT. CNC buy of 10,000: 10 bps STT.
    assert_eq!(state.apply_fill(&mis, &costs).unwrap().fee_paise, 69);
    assert_eq!(state.apply_fill(&swing, &costs).unwrap().fee_paise, 1069);
    // A sleeve handle cannot apply another sleeve's fill.
    assert_eq!(
        state
            .sleeve_mut(SleeveId::CashIntraday)
            .apply_fill(&swing, &costs),
        Err(BookError("fill_sleeve_mismatch"))
    );
    // Same symbol in two sleeves: two lots, each with its own cost.
    assert_eq!(
        state.sleeve(SleeveId::CashIntraday).intraday_units("INFY"),
        100
    );
    assert_eq!(state.sleeve(SleeveId::CashSwing).positions.len(), 1);
    assert_eq!(
        state.sleeve(SleeveId::CashIntraday).cash.settled_paise,
        rs(1_000_000) - rs(10_000) - 69
    );
    let t1 = Availability::BuyOnly { settles_on: day(2) };
    let mis_exit = Fill {
        order_id: "m2".into(),
        side: sell(ExitReason::MisSquareOff, t1),
        ..mis.clone()
    };
    // MIS sale: 2.5 bps STT, no DP. A same-day CNC sale is intraday too.
    assert_eq!(state.apply_fill(&mis_exit, &costs).unwrap().fee_paise, 339);
    let swing_half = Fill {
        order_id: "c2".into(),
        units: 50,
        side: sell(ExitReason::Target, t1),
        ..swing.clone()
    };
    assert_eq!(
        state.apply_fill(&swing_half, &costs).unwrap().fee_paise,
        120
    );
    let lot = &state.sleeve(SleeveId::CashSwing).positions[&(Product::Cnc, "INFY".to_string())];
    assert_eq!(
        (lot.units, lot.day_units, lot.cost_paise),
        (50, 50, rs(5_000))
    );
    // Proceeds fund purchases at once but stay buy-only until they settle.
    let intraday = &state.sleeve(SleeveId::CashIntraday).cash;
    assert_eq!(intraday.bucket(t1), rs(10_000) - 339);
    assert_eq!(intraday.total(), rs(1_000_000) - 69 - 339);
    // A purchase spends buy-only proceeds first.
    let again = Fill {
        order_id: "m3".into(),
        units: 1,
        ..mis.clone()
    };
    let applied = state.apply_fill(&again, &costs).unwrap();
    assert!(applied.cash.iter().all(|entry| entry.availability == t1));
    // Next session: the held CNC lot sells as delivery with the DP charge.
    state
        .apply_fill(
            &Fill {
                order_id: "m4".into(),
                units: 1,
                side: sell(ExitReason::MisSquareOff, t1),
                ..mis.clone()
            },
            &costs,
        )
        .unwrap();
    state.start_session(day(2)).unwrap();
    let delivered = Fill {
        order_id: "c3".into(),
        session: day(2),
        side: sell(
            ExitReason::SwingExit,
            Availability::BuyOnly { settles_on: day(3) },
        ),
        units: 50,
        ..swing
    };
    assert_eq!(
        state.apply_fill(&delivered, &costs).unwrap().fee_paise,
        500 + 1593 + 20
    );
    // Refusals leave the book untouched.
    let before = state.clone();
    let refusals = [
        (
            Fill {
                order_id: "x".into(),
                ..mis.clone()
            },
            "fill_session_mismatch",
        ),
        (
            Fill {
                order_id: "x".into(),
                session: day(2),
                side: sell(ExitReason::Stop, t1),
                ..mis.clone()
            },
            "sell_without_position",
        ),
        (
            Fill {
                order_id: "x".into(),
                session: day(2),
                units: 1_000_000,
                ..mis.clone()
            },
            "sleeve_cash_insufficient",
        ),
        (
            Fill {
                order_id: "x".into(),
                session: day(2),
                product: Product::Cnc,
                ..mis.clone()
            },
            "buy_product_invalid",
        ),
        (
            Fill {
                order_id: "x".into(),
                session: day(2),
                product: Product::Nrml,
                ..mis
            },
            "product_not_held_by_sleeve",
        ),
    ];
    for (bad, code) in &refusals {
        assert_eq!(state.apply_fill(bad, &costs), Err(BookError(code)));
    }
    assert_eq!(state, before);
}

#[test]
fn position_events_move_lots_without_inventing_prices() {
    let costs = costs();
    let mut state = book(day(1));
    let mis = fill(
        "m1",
        SleeveId::CashIntraday,
        Product::Mis,
        FillSide::Buy,
        10,
        rs(100),
    );
    state.apply_fill(&mis, &costs).unwrap();
    let record = |id: &str, sleeve, session, event| EventRecord {
        event_id: id.into(),
        sleeve,
        session,
        at_ms: 1,
        event,
    };
    let convert = |units| PositionEvent::ProductConversion {
        symbol: "INFY".into(),
        from: Product::Mis,
        to: Product::Cnc,
        units,
    };
    assert_eq!(
        state.apply_position_event(&record("e0", SleeveId::CashIntraday, day(1), convert(11))),
        Err(BookError("conversion_exceeds_position"))
    );
    // Swing never holds MIS, options never convert.
    let swing_record = record("e0", SleeveId::CashSwing, day(1), convert(1));
    assert_eq!(
        state.apply_position_event(&swing_record),
        Err(BookError("event_without_position"))
    );
    state
        .apply_position_event(&record("e1", SleeveId::CashIntraday, day(1), convert(4)))
        .unwrap();
    // CNC never converts back to MIS.
    let back = PositionEvent::ProductConversion {
        symbol: "INFY".into(),
        from: Product::Cnc,
        to: Product::Mis,
        units: 1,
    };
    assert_eq!(
        state.apply_position_event(&record("e9", SleeveId::CashIntraday, day(1), back)),
        Err(BookError("conversion_invalid"))
    );
    let sleeve = state.sleeve(SleeveId::CashIntraday);
    let lot = |product: Product| sleeve.positions[&(product, "INFY".to_string())].clone();
    assert_eq!(
        (lot(Product::Mis).units, lot(Product::Mis).cost_paise),
        (6, rs(600))
    );
    assert_eq!(
        (
            lot(Product::Cnc).units,
            lot(Product::Cnc).cost_paise,
            lot(Product::Cnc).day_units
        ),
        (4, rs(400), 4)
    );
    let cash_before = sleeve.cash.clone();
    // The rest converts too; rollover then finds no MIS lot.
    state
        .apply_position_event(&record("e2", SleeveId::CashIntraday, day(1), convert(6)))
        .unwrap();
    assert_eq!(
        state.sleeve(SleeveId::CashIntraday).cash,
        cash_before,
        "a conversion moves no cash"
    );
    assert_eq!(state.rollover_ready(), Ok(()));
    state.start_session(day(2)).unwrap();
    let action = |id: &str, event| CorporateAction {
        action_id: id.into(),
        event,
    };
    let split = action(
        "s",
        PositionEvent::Split {
            symbol: "INFY".into(),
            from_units: 1,
            to_units: 2,
        },
    );
    let records = state.corporate_records(&split, 5).unwrap();
    assert_eq!(records.len(), 1, "only the holding sleeve");
    assert_eq!(records[0].event_id, "s:cash_intraday");
    state.apply_position_event(&records[0]).unwrap();
    let bonus = action(
        "b",
        PositionEvent::Bonus {
            symbol: "INFY".into(),
            held: 2,
            bonus: 1,
        },
    );
    let bonus_records = state.corporate_records(&bonus, 6).unwrap();
    state.apply_position_event(&bonus_records[0]).unwrap();
    let lot = &state.sleeve(SleeveId::CashIntraday).positions[&(Product::Cnc, "INFY".to_string())];
    assert_eq!(
        (lot.units, lot.cost_paise),
        (30, rs(1_000)),
        "split and bonus keep cost"
    );
    let odd = action(
        "o",
        PositionEvent::Bonus {
            symbol: "INFY".into(),
            held: 7,
            bonus: 1,
        },
    );
    let odd_records = state.corporate_records(&odd, 7).unwrap();
    assert_eq!(
        state.apply_position_event(&odd_records[0]),
        Err(BookError("corporate_action_fractional_units"))
    );
    let t3 = Availability::BuyOnly { settles_on: day(3) };
    let dividend = action(
        "d",
        PositionEvent::Dividend {
            symbol: "INFY".into(),
            per_unit_paise: 250,
            proceeds: t3,
        },
    );
    let dividend_records = state.corporate_records(&dividend, 8).unwrap();
    let cash = state.apply_position_event(&dividend_records[0]).unwrap();
    assert_eq!(cash[0].delta_paise, 30 * 250);
    let conversion = action("c", convert(1));
    assert_eq!(
        state.corporate_records(&conversion, 9),
        Err(BookError("corporate_action_invalid"))
    );
    // An option expires at the exchange's settlement price.
    let option = Fill {
        session: day(2),
        ..fill(
            "o1",
            SleeveId::Options,
            Product::Nrml,
            FillSide::Buy,
            75,
            rs(10),
        )
    };
    state.apply_fill(&option, &costs).unwrap();
    let expiry = PositionEvent::ExpirySettle {
        symbol: "NIFTY-CE".into(),
        settle_price_paise: rs(30),
        fee_paise: 12,
        proceeds: t3,
    };
    let cash = state
        .apply_position_event(&record("x1", SleeveId::Options, day(2), expiry))
        .unwrap();
    assert_eq!(
        cash.iter().map(|entry| entry.delta_paise).sum::<i64>(),
        75 * rs(30) - 12
    );
    assert!(state.options_flat());
}

#[test]
fn rollover_settles_due_proceeds_and_resets_intraday_units() {
    let costs = costs();
    let mut state = book(day(1));
    let buy = fill(
        "c1",
        SleeveId::CashSwing,
        Product::Cnc,
        FillSide::Buy,
        10,
        rs(100),
    );
    state.apply_fill(&buy, &costs).unwrap();
    let t3 = Availability::BuyOnly { settles_on: day(3) };
    state
        .apply_fill(
            &Fill {
                order_id: "c2".into(),
                units: 4,
                side: sell(ExitReason::Target, t3),
                ..buy.clone()
            },
            &costs,
        )
        .unwrap();
    let mis = fill(
        "m1",
        SleeveId::CashIntraday,
        Product::Mis,
        FillSide::Buy,
        1,
        rs(100),
    );
    state.apply_fill(&mis, &costs).unwrap();
    assert_eq!(state.rollover_ready(), Err(BookError("rollover_mis_open")));
    assert_eq!(
        state.start_session(day(1)),
        Err(BookError("session_not_after_current"))
    );
    let entries = state.start_session(day(2)).unwrap();
    assert!(entries.is_empty(), "nothing settles before its date");
    let swing = state.sleeve(SleeveId::CashSwing);
    assert_eq!(swing.intraday_units("INFY"), 0);
    let proceeds = swing.cash.bucket(t3);
    assert!(proceeds > 0);
    let entries = state.settle_cash_for_session(day(3));
    assert_eq!(
        entries.iter().map(|entry| entry.delta_paise).sum::<i64>(),
        0
    );
    let swing = state.sleeve(SleeveId::CashSwing);
    assert!(swing.cash.buy_only_paise.is_empty());
    assert_eq!(swing.cash.bucket(Availability::Settled), swing.cash.total());
}

#[test]
fn reconcile_replays_logs_to_the_paisa() {
    let costs = costs();
    let digest = "c".repeat(64);
    let opening = Opening {
        session: day(1),
        capitals: SleeveId::ALL
            .iter()
            .map(|id| (*id, rs(1_000_000)))
            .collect(),
    };
    let (mut state, mut ledger) = BookState::open(opening.session, &opening.capitals).unwrap();
    let mut log = Vec::new();
    let t2 = Availability::BuyOnly { settles_on: day(2) };
    let buy = fill(
        "c1",
        SleeveId::CashSwing,
        Product::Cnc,
        FillSide::Buy,
        10,
        rs(100),
    );
    let exit = Fill {
        order_id: "c2".into(),
        units: 3,
        side: sell(ExitReason::Target, t2),
        ..buy.clone()
    };
    for fill in [buy, exit] {
        let applied = state.apply_fill(&fill, &costs).unwrap();
        ledger.extend(applied.cash);
        log.push(LogEntry::Fill {
            fill,
            fee_paise: applied.fee_paise,
            cost_stack: digest.clone(),
        });
    }
    ledger.extend(state.start_session(day(2)).unwrap());
    log.push(LogEntry::Roll { to_session: day(2) });
    let dividend = EventRecord {
        event_id: "d".into(),
        sleeve: SleeveId::CashSwing,
        session: day(2),
        at_ms: 3,
        event: PositionEvent::Dividend {
            symbol: "INFY".into(),
            per_unit_paise: 100,
            proceeds: Availability::Settled,
        },
    };
    ledger.extend(state.apply_position_event(&dividend).unwrap());
    log.push(LogEntry::Event(dividend));
    state.sleeve_mut(SleeveId::CashSwing).mark(
        Product::Cnc,
        "INFY",
        Mark {
            paise: rs(101),
            ms: 4,
        },
    );
    let stacks = BTreeMap::from([(digest.clone(), costs)]);
    assert_eq!(
        reconcile_from_logs(&opening, &log, &stacks, &ledger, &state),
        Ok(())
    );
    // One paisa off anywhere fails.
    let mut short = ledger.clone();
    short[1].delta_paise -= 1;
    assert_eq!(
        reconcile_from_logs(&opening, &log, &stacks, &short, &state),
        Err(BookError("reconcile_cash_ledger_mismatch"))
    );
    let mut wrong_fee = log.clone();
    if let LogEntry::Fill { fee_paise, .. } = &mut wrong_fee[0] {
        *fee_paise += 1;
    }
    assert_eq!(
        reconcile_from_logs(&opening, &wrong_fee, &stacks, &ledger, &state),
        Err(BookError("reconcile_fee_mismatch"))
    );
    let mut sleeves: BTreeMap<_, _> = state
        .sleeves()
        .map(|(id, book)| (id, book.clone()))
        .collect();
    let lot = sleeves
        .get_mut(&SleeveId::CashSwing)
        .unwrap()
        .positions
        .get_mut(&(Product::Cnc, "INFY".to_string()))
        .unwrap();
    lot.cost_paise += 1;
    let tampered =
        BookState::from_parts(day(2), sleeves, RiskState::default(), state.authority()).unwrap();
    assert_eq!(
        reconcile_from_logs(&opening, &log, &stacks, &ledger, &tampered),
        Err(BookError("reconcile_positions_mismatch"))
    );
}
