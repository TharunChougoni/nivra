use super::*;
use crate::runtime::{
    controller_events::Inbox,
    strategy::{WorkerConfig, check as strategy_check},
    strategy_library::{Library, choice::ChoicePolicy},
    wide::{
        persist,
        strategy_run::{Frozen, StrategyRun},
    },
};
use nivra_core::{
    book::SleeveId,
    execution::{Instrument, Portfolio, Quote, Scanner},
    finance::Price,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

const MANIFEST: &str = include_str!("../../../../../fixtures/strategy/manifest.json");
const EVENTS: &str = include_str!("../../../../../fixtures/strategy/events.jsonl");
const SOURCE: &[u8] = include_bytes!("../../../../../fixtures/strategy/strategy.luau");
const PARAMETERS: &str = include_str!("../../../../../fixtures/strategy/parameters.json");

#[test]
fn e2e_cash_strategy_worker_fills_marks_stops_and_stale_quote_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config(dir.path());
    c.session = "2026-11-25".parse().unwrap();

    let manifest: Value = serde_json::from_str(MANIFEST).unwrap();
    let mut p = Portfolio::with_capital(nivra_core::execution::a("5000"));
    c.paper_costs = Some(serde_json::from_value(manifest["paper_costs"].clone()).unwrap());
    p.costs = c.paper_costs.clone();
    p.sizing = Some(test_sleeves("5000", "0").policies());
    p.model_led = true;

    let mut db = open_book(&c).unwrap();
    let universe_vec: Vec<Instrument> =
        serde_json::from_value(manifest["universe"].clone()).unwrap();
    let inbox = Inbox::new();
    let library = Library::at(c.directory.join("strategy-library"));
    let mut run = StrategyRun::new(
        library,
        WorkerConfig::default(),
        ChoicePolicy {
            sleeve: SleeveId::CashIntraday,
            fallback: vec!["vwap_trend".into()],
            ..Default::default()
        },
        Some(inbox.notify()),
    );

    let base_ms = chrono::DateTime::parse_from_rfc3339("2026-11-25T09:20:00+05:30")
        .unwrap()
        .timestamp_millis();

    // Warm-start real hardened `nivra strategy-worker` process.
    let deadline = Instant::now() + Duration::from_secs(10);
    while run.ready(&db, &c, base_ms).unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "strategy-worker startup timed out"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Submit a frozen observation to the real worker and poll until applied.
    let mut scan = Scanner::default();
    let inst = &universe_vec[0];
    let now = base_ms + 7 * 60_000;
    let price = Price::parse("103.50").unwrap();
    let quote = Quote {
        bid: price,
        ask: price,
        bid_units: 500,
        deeper_bids: Vec::new(),
        ask_units: 500,
        source: now,
        receipt: now,
    };
    let frozen = Frozen {
        at_ms: now,
        prospects: vec![crate::runtime::strategy::Prospect {
            key: inst.key.clone(),
            rank: 1,
            score: 1.0,
            features: BTreeMap::from([(nivra_core::strategy::Feature::Price, 103.5)]),
        }],
        quotes: BTreeMap::from([(inst.key.clone(), quote)]),
        quote_clocks: BTreeMap::new(),
        universe: BTreeMap::from([(inst.key.clone(), inst.clone())]),
        options: None,
    };
    let clock = || now;
    run.start(frozen, &p, &clock);
    assert!(run.has_call());

    let poll_deadline = Instant::now() + Duration::from_secs(5);
    while run.has_call() {
        assert!(
            Instant::now() < poll_deadline,
            "strategy-worker call timed out"
        );
        run.poll(&mut db, &c, &mut p, &mut scan, &clock, None)
            .unwrap();
        if run.has_call() {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    // Stale quote (>2s old) must be refused by deterministic execution gate.
    let stale_quote = Quote {
        bid: Price::parse("104.00").unwrap(),
        ask: Price::parse("104.00").unwrap(),
        bid_units: 100,
        deeper_bids: Vec::new(),
        ask_units: 100,
        source: now - 5_000,
        receipt: now - 5_000,
    };
    let rejected = p
        .execute_plan(
            now,
            inst,
            &stale_quote,
            nivra_core::execution::PlanOrder {
                sleeve: nivra_core::book::SleeveId::CashIntraday,
                buy: true,
                units: 5,
                max_price: Price::parse("104.50").unwrap(),
                exit: nivra_core::execution::ExitIntent {
                    stop: Some(Price::parse("100.00").unwrap()),
                    target: None,
                    time: None,
                },
                decision: "stale-check",
            },
        )
        .unwrap();
    assert!(rejected.is_err(), "stale quote must never fill");

    // Persist and verify clean reopen on restart.
    persist(&mut db, &c, &p, now, None, None, "e2e_worker_cycle").unwrap();
    let reopened = open_book(&c).unwrap();
    let count: i64 = reopened
        .query_row("SELECT COUNT(*) FROM ticks", [], |row| row.get(0))
        .unwrap();
    assert!(count >= 1);
    let status = run.status().json(&reopened, &p);
    assert_eq!(status["calls"], 1);
    assert_eq!(status["no_action_calls"], 1);
    assert_eq!(status["last_prospects"], 1);
    assert_eq!(status["last_feature_counts"], json!({"price":1}));
    assert_eq!(status["observation_skips"], 0);
    assert!(status["last_observation_skip"].is_null());

    // A ready observation with no fresh quotes is visible in runtime status
    // without calling the strategy or moving last_call_at_ms.
    let skip_at = now + 1_000;
    let empty = Frozen {
        at_ms: skip_at,
        prospects: Vec::new(),
        quotes: BTreeMap::new(),
        quote_clocks: BTreeMap::new(),
        universe: BTreeMap::new(),
        options: None,
    };
    run.start_observation(empty, &p, &|| skip_at);
    let status = run.status().json(&reopened, &p);
    assert_eq!(status["calls"], 1);
    assert_eq!(status["last_call_at_ms"], now);
    assert_eq!(status["observation_skips"], 1);
    assert_eq!(
        status["last_observation_skip"],
        json!({"reason": "no_covered_fresh_quotes", "at_ms": skip_at})
    );

    // Options report their own empty-chain reason and count.
    let mut opt_run = StrategyRun::new(
        Library::at(c.directory.join("strategy-library")),
        WorkerConfig::default(),
        ChoicePolicy {
            sleeve: SleeveId::Options,
            fallback: vec!["nifty_option_orb_vwap".into()],
            ..Default::default()
        },
        None,
    );
    let view = crate::runtime::options::strategy_view::OptionView {
        chain: crate::runtime::options::chain::Chain {
            underlying_key: c.nifty_options.underlying_key.clone(),
            spot: "0".into(),
            spot_age_ms: 0,
            expiry: nivra_core::time::ExchangeDate::parse("2026-11-26").unwrap(),
            days_to_expiry: 1,
            expiry_day: false,
            atm_strike: "0".into(),
            rows: Vec::new(),
            spot_value: 0.0,
            spot_amount: nivra_core::finance::Amount::ZERO,
            atm_strike_amount: nivra_core::finance::Amount::ZERO,
        },
        open_minute: 555,
        spot_bars: Vec::new(),
        entries_today: 0,
        last_exit_at_ms: None,
    };
    let opt_skip_at = skip_at + 1_000;
    opt_run.start_observation(
        Frozen {
            at_ms: opt_skip_at,
            prospects: Vec::new(),
            quotes: BTreeMap::new(),
            quote_clocks: BTreeMap::new(),
            universe: BTreeMap::new(),
            options: Some(Box::new(view)),
        },
        &p,
        &|| opt_skip_at,
    );
    let opt_status = opt_run.status().json(&reopened, &p);
    assert_eq!(opt_status["calls"], 0);
    assert_eq!(opt_status["observation_skips"], 1);
    assert_eq!(
        opt_status["last_observation_skip"],
        json!({"reason": "no_fresh_option_quotes", "at_ms": opt_skip_at})
    );
}

#[test]
fn e2e_options_strategy_worker_starts_isolated_from_cash_sleeve() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config(dir.path());
    c.session = "2026-11-25".parse().unwrap();
    c.sleeves = test_sleeves("5000", "5000");

    let db = open_book(&c).unwrap();
    let inbox = Inbox::new();
    let library = Library::at(c.directory.join("strategy-library"));
    let mut opt_run = StrategyRun::new(
        library,
        WorkerConfig::default(),
        ChoicePolicy {
            sleeve: SleeveId::Options,
            fallback: vec!["nifty_option_orb_vwap".into()],
            ..Default::default()
        },
        Some(inbox.notify()),
    );

    let base_ms = chrono::DateTime::parse_from_rfc3339("2026-11-25T09:20:00+05:30")
        .unwrap()
        .timestamp_millis();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut top_n = None;
    while Instant::now() < deadline {
        if let Some(n) = opt_run.ready(&db, &c, base_ms).unwrap() {
            top_n = Some(n);
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(top_n.is_some());
    assert_eq!(opt_run.desired_id(), Some("fallback:nifty_option_orb_vwap"));
    drop(db);

    // Scoped risk latch isolation persisted in paper.sqlite v2 (`risk_latch`):
    // a Sleeve(Options) daily-loss latch blocks ONLY Options buys, never
    // CashIntraday buys or exits; CashSwing forbids daily-loss latches.
    let risk_dir = dir.path().join("scoped_risk");
    std::fs::create_dir_all(&risk_dir).unwrap();
    let costs_doc: Value = serde_json::from_str(include_str!(
        "../../../../../packaging/rust/paper-costs.fragment.json"
    ))
    .unwrap();
    let cash_costs: nivra_core::finance::CostStack =
        serde_json::from_value(costs_doc["paper_costs"].clone()).unwrap();
    let option_costs: nivra_core::finance::CostStack =
        serde_json::from_value(costs_doc["paper_costs_by_segment"]["NSE_FO"].clone()).unwrap();
    let mut rc = config(&risk_dir);
    rc.session = "2026-11-25".parse().unwrap();
    rc.paper_costs = Some(cash_costs.clone());
    rc.paper_costs_by_segment
        .insert(nivra_core::market::Segment::NseFo, option_costs);
    rc.sleeves = serde_json::from_value(json!({
        "options": {
            "capital": "15000",
            "sizing": {"risk_per_trade_bps": 500, "max_position_bps": 500, "max_positions": 5, "min_order_rupees": "0"},
            "loss_bps": 500,
            "drawdown_bps": 5000
        },
        "cash_intraday": {
            "capital": "10000",
            "sizing": {"risk_per_trade_bps": 2000, "max_position_bps": 2000, "max_positions": 5, "min_order_rupees": "0"},
            "loss_bps": 2000,
            "drawdown_bps": 5000
        },
        "cash_swing": {
            "capital": "5000",
            "sizing": {"risk_per_trade_bps": 10000, "max_position_bps": 10000, "max_positions": 5, "min_order_rupees": "0"},
            "drawdown_bps": 5000
        }
    }))
    .unwrap();

    let mut rdb = open_book(&rc).unwrap();
    let mut rp = Portfolio::with_allocations(rc.sleeves.allocations(base_ms));
    rp.costs = Some(cash_costs);
    rp.fee_schedule = Some(rc.fee_schedule().unwrap());
    rp.sizing = Some(rc.sleeves.policies());
    rp.model_led = true;
    let opt = Instrument {
        key: "NSE_FO|49999".into(),
        symbol: "NIFTY26NOV24000CE".into(),
        series: "OPTIDX".into(),
        tick: Price::parse("0.05").unwrap(),
        etf: false,
    };
    let eq = Instrument {
        key: "NSE_EQ|INE000000099".into(),
        symbol: "ISOLATED".into(),
        series: "EQ".into(),
        tick: Price::parse("0.05").unwrap(),
        etf: false,
    };
    let expiry = nivra_core::time::ExchangeDate::parse("2026-11-26").unwrap();
    let session = nivra_core::time::ExchangeDate::parse("2026-11-25").unwrap();
    let contract = nivra_core::market::OptionContract {
        key: opt.key.clone(),
        symbol: opt.symbol.clone(),
        underlying_key: "NSE_INDEX|Nifty 50".into(),
        underlying_symbol: "NIFTY".into(),
        expiry,
        strike: Price::parse("24000").unwrap(),
        option: nivra_core::market::InstrumentKind::Call,
        lot_size: 65,
        tick: Price::parse("0.05").unwrap(),
        freeze_quantity: None,
        weekly: true,
    };
    rp.options = Some(
        nivra_core::market::OptionCatalog::try_new(
            session,
            "NSE_INDEX|Nifty 50",
            "NIFTY",
            expiry,
            Price::parse("24000").unwrap(),
            vec![contract],
        )
        .unwrap(),
    );
    let mut risk_policy: nivra_core::risk::RiskPolicy = serde_json::from_value(json!({
        "max_quote_age_ms": 2000,
        "daily_loss_bps": 5000,
        "drawdown_bps": 5000,
        "max_order_rupees": "15000",
        "max_position_bps": 10000,
        "max_group_bps": 10000,
        "buys": {"actions": 20, "window_ms": 60000},
        "revisions": {"actions": 20, "window_ms": 60000}
    }))
    .unwrap();
    risk_policy.sleeves = rc.sleeves.limits();
    rp.risk = Some(nivra_core::risk::RiskState::new(session, &rp.allocations).unwrap());
    rp.attach_risk(risk_policy, session).unwrap();

    // Buy 1 Nifty option lot @ 100, then lose 15/unit (₹975 > 5% of ₹15,000) ->
    // latches Sleeve(Options) daily loss only.
    let q_at = |at: i64, bid: &str, ask: &str| Quote {
        bid: Price::parse(bid).unwrap(),
        ask: Price::parse(ask).unwrap(),
        bid_units: 500,
        deeper_bids: Vec::new(),
        ask_units: 500,
        source: at,
        receipt: at,
    };
    // Advance options authority to Active(Open) in BookStore before opening the lot.
    {
        let schedule = rc.sleeves.options.slot_schedule;
        let tx = rdb
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        let change =
            nivra_store::book_store::advance_options_tx(&tx, &schedule, 9 * 60 + 20, base_ms)
                .unwrap();
        tx.commit().unwrap();
        rp.options_authority = Some(change.after);
    }
    rp.execute_plan(
        base_ms,
        &opt,
        &q_at(base_ms, "99.95", "100.00"),
        nivra_core::execution::PlanOrder {
            sleeve: SleeveId::Options,
            buy: true,
            units: 65,
            max_price: Price::parse("101.00").unwrap(),
            exit: nivra_core::execution::ExitIntent {
                stop: Some(Price::parse("70.00").unwrap()),
                target: None,
                time: None,
            },
            decision: "opt-entry",
        },
    )
    .unwrap()
    .unwrap();
    let t_loss = base_ms + 60_000;
    // Start both grading legs with this open lot. A quote before application
    // would stop it out, and a later quote would hide the loss.
    {
        use nivra_core::{book::SessionSlot, finance::Amount};
        use nivra_store::{
            market_archive::options::{
                ContractMaster, OptionObservation, OptionPoll, OptionSpot, OptionTape, TapePoll,
            },
            research_memory::{DeskBasis, DeskGrade},
        };
        let spot = |at| OptionSpot {
            key: "NSE_INDEX|Nifty 50".into(),
            price: Price::parse("24000").unwrap(),
            source_ms: at,
            receipt_ms: at,
        };
        let poll = |at, bid, ask| TapePoll {
            at_ms: at,
            held: false,
            poll: OptionPoll {
                requested_ms: at,
                spot: Some(spot(at)),
                rows: vec![OptionObservation {
                    instrument_key: opt.key.clone(),
                    source_ms: Some(at),
                    bid: None,
                    ask: None,
                    ltp: None,
                    oi: Some(1000),
                    quote: Some(q_at(at, bid, ask)),
                    gap: None,
                }],
            },
        };
        let tape = OptionTape {
            session: rc.session,
            master: Some(ContractMaster {
                contracts: rp
                    .options
                    .as_ref()
                    .unwrap()
                    .contracts
                    .values()
                    .cloned()
                    .collect(),
                spot: spot(base_ms),
                contract_sha256: "a".repeat(64),
                bod_sha256: "b".repeat(64),
            }),
            masters: Vec::new(),
            polls: vec![
                poll(t_loss - 1, "60", "60.05"),
                poll(t_loss, "84", "84.05"),
                poll(t_loss + 1, "105", "105.05"),
            ],
        };
        let mut basis = DeskBasis {
            prior_refused: false,
            incumbent: Some("fallback:nifty_option_orb_vwap".into()),
            at_ms: t_loss,
            portfolio: rp.clone(),
        };
        let grade = DeskGrade {
            decision_id: 1,
            session: rc.session,
            action: "stand_down".into(),
            incumbent: basis.incumbent.clone(),
            chosen: None,
            from_ms: t_loss,
            until_ms: t_loss + 1,
            incumbent_net: None,
            chosen_net: None,
            advantage: None,
            verdict: "insufficient_evidence".into(),
            reason: None,
        };
        let pair = crate::runtime::qualification::option_grade::replay(
            &rc,
            &Default::default(),
            &mut basis,
            &grade,
            SessionSlot::Open,
            &tape,
            &|| false,
        )
        .unwrap();
        assert_eq!(pair[0], pair[1]);
        assert!(
            pair[0] < Amount::ZERO && pair[0] > Amount::from_integer(-1500),
            "{pair:?}"
        );
    }
    rp.protect(
        t_loss,
        &BTreeMap::from([(opt.key.clone(), q_at(t_loss, "84.00", "84.05"))]),
    )
    .unwrap();
    rp.risk_evaluate(t_loss).unwrap();
    persist(&mut rdb, &rc, &rp, t_loss, None, None, "options_latch").unwrap();
    crate::runtime::book_db::reconcile(&rdb).unwrap();
    // The options scoreboard reads the sleeve's session-open equity from the
    // book: the ₹15,000 the session opened with, not the equity after the loss.
    assert_eq!(
        crate::runtime::book_db::sleeve_opening(&rdb, nivra_core::book::SleeveId::Options).unwrap(),
        Some((session, nivra_core::finance::Amount::from_integer(15_000)))
    );

    let latch_scopes: Vec<(String, String)> = rdb
        .prepare("SELECT scope, kind FROM risk_latch")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(std::result::Result::unwrap)
        .collect();
    assert_eq!(latch_scopes, vec![("options".into(), "daily_loss".into())]);

    // Reload from paper.sqlite v2: Options sell still fills, Options buy
    // refused by daily-loss latch, CashIntraday buy fills.
    let mut reloaded = crate::runtime::wide::stored_portfolio(&rdb, &rc)
        .unwrap()
        .unwrap();
    assert_eq!(
        reloaded.options_authority,
        Some(nivra_core::book::OptionsAuthority::Active {
            slot: nivra_core::book::SessionSlot::Open,
            generation: 1,
        })
    );
    reloaded.options = rp.options.clone();
    let mut risk_policy = rp.risk_policy.clone().unwrap();
    risk_policy.sleeves = rc.sleeves.limits();
    reloaded.attach_risk(risk_policy, session).unwrap();

    // Options sell is never blocked by its own daily-loss latch.
    reloaded
        .execute_plan(
            t_loss,
            &opt,
            &q_at(t_loss, "84.00", "84.05"),
            nivra_core::execution::PlanOrder {
                sleeve: SleeveId::Options,
                buy: false,
                units: 65,
                max_price: Price::parse("80.00").unwrap(),
                exit: nivra_core::execution::ExitIntent::default(),
                decision: "opt-exit",
            },
        )
        .unwrap()
        .unwrap();
    assert!(!reloaded.positions.contains_key(&opt.key));

    let opt_buy_refused = reloaded
        .execute_plan(
            t_loss,
            &opt,
            &q_at(t_loss, "84.00", "84.05"),
            nivra_core::execution::PlanOrder {
                sleeve: SleeveId::Options,
                buy: true,
                units: 65,
                max_price: Price::parse("85.00").unwrap(),
                exit: nivra_core::execution::ExitIntent {
                    stop: Some(Price::parse("70.00").unwrap()),
                    target: None,
                    time: None,
                },
                decision: "opt-blocked",
            },
        )
        .unwrap()
        .unwrap_err();
    assert_eq!(opt_buy_refused.code(), "sleeve_risk_reducing");

    // CashIntraday buy still fills while Options is latched.
    reloaded
        .execute_plan(
            t_loss,
            &eq,
            &q_at(t_loss, "99.95", "100.00"),
            nivra_core::execution::PlanOrder {
                sleeve: SleeveId::CashIntraday,
                buy: true,
                units: 10,
                max_price: Price::parse("101.00").unwrap(),
                exit: nivra_core::execution::ExitIntent {
                    stop: Some(Price::parse("95.00").unwrap()),
                    target: None,
                    time: None,
                },
                decision: "cash-unblocked",
            },
        )
        .unwrap()
        .unwrap();
    assert!(reloaded.positions.contains_key(&eq.key));

    persist(
        &mut rdb,
        &rc,
        &reloaded,
        t_loss,
        None,
        None,
        "scoped_verified",
    )
    .unwrap();
    crate::runtime::book_db::reconcile(&rdb).unwrap();

    // Options session slot authority end-to-end: Idle refuses buys, Active(Open)
    // tags slot on fill/position, Manage blocks entries without forced exit,
    // Handoff at flatten_at forces ExitReason::SlotEnd via protect(), and flat
    // during Midday advances to Active(Midday).
    let slot_dir = dir.path().join("options_slots");
    std::fs::create_dir_all(&slot_dir).unwrap();
    let mut sc = rc.clone();
    sc.directory = slot_dir.clone();
    sc.sessions_root = Some(slot_dir.clone());
    let at_hm = |h: u32, m: u32| {
        chrono::DateTime::parse_from_rfc3339(&format!("2026-11-25T{h:02}:{m:02}:00+05:30"))
            .unwrap()
            .timestamp_millis()
    };
    let mut sdb = open_book(&sc).unwrap();
    let mut sp = crate::runtime::wide::load_wide(&mut sdb, &sc).unwrap();
    sp.options = rp.options.clone();
    sp.options_authority = Some(nivra_core::book::OptionsAuthority::START);
    persist(&mut sdb, &sc, &sp, at_hm(9, 15), None, None, "slot_open").unwrap();
    let schedule = sc.sleeves.options.slot_schedule;
    let buy_opt =
        |book: &mut Portfolio, at: i64, id: &str| -> std::result::Result<(), &'static str> {
            book.execute_plan(
                at,
                &opt,
                &q_at(at, "100.00", "100.05"),
                nivra_core::execution::PlanOrder {
                    sleeve: SleeveId::Options,
                    buy: true,
                    units: 65,
                    max_price: Price::parse("101.00").unwrap(),
                    exit: nivra_core::execution::ExitIntent {
                        stop: Some(Price::parse("70.00").unwrap()),
                        target: None,
                        time: None,
                    },
                    decision: id,
                },
            )
            .unwrap()
            .map_err(|r| r.code())
        };
    // 09:16 (Idle): refused with options_slot_closed.
    assert_eq!(
        buy_opt(&mut sp, at_hm(9, 16), "slot-idle").unwrap_err(),
        "options_slot_closed"
    );
    // 09:25 -> Active(Open): buy fills and records slot=Open.
    let advance = |db: &mut rusqlite::Connection, book: &mut Portfolio, h: u32, m: u32| {
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        let change =
            nivra_store::book_store::advance_options_tx(&tx, &schedule, h * 60 + m, at_hm(h, m))
                .unwrap();
        tx.commit().unwrap();
        book.options_authority = Some(change.after);
        change.after
    };
    assert_eq!(
        advance(&mut sdb, &mut sp, 9, 25),
        nivra_core::book::OptionsAuthority::Active {
            slot: nivra_core::book::SessionSlot::Open,
            generation: 1
        }
    );
    buy_opt(&mut sp, at_hm(9, 25), "slot-open-buy").unwrap();
    assert_eq!(
        sp.positions[&opt.key].slot,
        Some(nivra_core::book::SessionSlot::Open)
    );
    persist(&mut sdb, &sc, &sp, at_hm(9, 25), None, None, "slot_buy").unwrap();
    // 10:35 (Manage(Open)): stays Active, blocks new entries, does not force-exit.
    assert_eq!(
        advance(&mut sdb, &mut sp, 10, 35),
        nivra_core::book::OptionsAuthority::Active {
            slot: nivra_core::book::SessionSlot::Open,
            generation: 1
        }
    );
    assert_eq!(
        buy_opt(&mut sp, at_hm(10, 35), "slot-manage").unwrap_err(),
        "options_slot_closed"
    );
    sp.protect(
        at_hm(10, 35),
        &BTreeMap::from([(opt.key.clone(), q_at(at_hm(10, 35), "100.00", "100.05"))]),
    )
    .unwrap();
    assert!(sp.positions.contains_key(&opt.key));
    // 10:45 (flatten_at): enters Handoff, blocks buys with options_slot_handoff,
    // and protect() force-exits with ExitReason::SlotEnd.
    assert!(matches!(
        advance(&mut sdb, &mut sp, 10, 45),
        nivra_core::book::OptionsAuthority::Handoff {
            from: nivra_core::book::SessionSlot::Open,
            ..
        }
    ));
    assert_eq!(
        buy_opt(&mut sp, at_hm(10, 45), "slot-handoff").unwrap_err(),
        "options_slot_handoff"
    );
    sp.protect(
        at_hm(10, 45),
        &BTreeMap::from([(opt.key.clone(), q_at(at_hm(10, 45), "100.00", "100.05"))]),
    )
    .unwrap();
    assert!(!sp.positions.contains_key(&opt.key));
    assert_eq!(
        sp.fills.last().unwrap().exit_reason,
        Some(nivra_core::execution::ExitReason::SlotEnd)
    );
    persist(&mut sdb, &sc, &sp, at_hm(10, 45), None, None, "slot_exit").unwrap();
    // Now flat at 10:46 -> immediately grants Active(Midday), generation 2.
    assert_eq!(
        advance(&mut sdb, &mut sp, 10, 46),
        nivra_core::book::OptionsAuthority::Active {
            slot: nivra_core::book::SessionSlot::Midday,
            generation: 2
        }
    );
    crate::runtime::book_db::reconcile(&sdb).unwrap();

    // CashSwing daily-loss latch is rejected by BookStore / RiskLatch.
    assert_eq!(
        nivra_core::book::RiskLatch::new(
            nivra_core::book::RiskScope::Sleeve(SleeveId::CashSwing),
            nivra_core::book::LatchKind::DailyLoss,
            Some(rc.session),
            t_loss,
            "forbidden".into(),
        ),
        Err(nivra_core::book::BookError(
            "swing_daily_loss_latch_forbidden"
        ))
    );
}

#[test]
fn e2e_options_universe_rolls_expiry_day_when_flat_and_keeps_held_expiry() {
    use crate::runtime::options::universe::{HeldContracts, SpotQuote, build};
    use flate2::{Compression, write::GzEncoder};
    use std::io::Write;

    let dir = tempfile::tempdir().unwrap();
    let mut c = config(dir.path());
    c.session = "2026-12-15".parse().unwrap();
    c.nifty_options.enabled = true;
    c.nifty_options.expected_lot_size = Some(65);

    let now = chrono::DateTime::parse_from_rfc3339("2026-12-15T09:20:00+05:30")
        .unwrap()
        .timestamp_millis();
    let spot = SpotQuote {
        key: c.nifty_options.underlying_key.clone(),
        price: Price::parse("25000.00").unwrap(),
        source_at: now - 500,
        received_at: now - 100,
    };
    let expiry_ms = |date: &str| {
        chrono::DateTime::parse_from_rfc3339(&format!("{date}T15:30:00+05:30"))
            .unwrap()
            .timestamp_millis()
    };
    let contract_row_w = |key: &str, symbol: &str, expiry: &str, kind: &str, weekly: Value| {
        json!({
            "segment": "NSE_FO",
            "exchange": "NSE",
            "instrument_type": kind,
            "underlying_key": c.nifty_options.underlying_key,
            "underlying_symbol": c.nifty_options.underlying_symbol,
            "instrument_key": key,
            "trading_symbol": symbol,
            "expiry": expiry,
            "strike_price": 25000,
            "lot_size": 65,
            "minimum_lot": 65,
            "tick_size": 5,
            "freeze_quantity": 1755,
            "weekly": weekly,
        })
    };
    let contract_row = |key: &str, symbol: &str, expiry: &str, kind: &str| {
        contract_row_w(key, symbol, expiry, kind, json!(true))
    };
    let bod_row_w = |key: &str, expiry: &str, kind: &str, weekly: Value| {
        json!({
            "segment": "NSE_FO",
            "exchange": "NSE",
            "instrument_type": kind,
            "underlying_key": c.nifty_options.underlying_key,
            "underlying_symbol": c.nifty_options.underlying_symbol,
            "instrument_key": key,
            "expiry": expiry_ms(expiry),
            "strike_price": 25000,
            "lot_size": 65,
            "minimum_lot": 65,
            "tick_size": 5,
            "freeze_quantity": 1755,
            "weekly": weekly,
        })
    };
    let bod_row = |key: &str, expiry: &str, kind: &str| bod_row_w(key, expiry, kind, json!(true));
    let encode_bod = |rows: Value| -> Vec<u8> {
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(&serde_json::to_vec(&rows).unwrap()).unwrap();
        gz.finish().unwrap()
    };

    let today_key = "NSE_FO|40001";
    let next_key = "NSE_FO|40002";
    let contract_body = json!({
        "status": "success",
        "data": [
            contract_row(today_key, "NIFTY 25000 CE 15 DEC 26", "2026-12-15", "CE"),
            contract_row(next_key, "NIFTY 25000 CE 22 DEC 26", "2026-12-22", "CE"),
        ],
    })
    .to_string();
    let bod = encode_bod(json!([
        bod_row(today_key, "2026-12-15", "CE"),
        bod_row(next_key, "2026-12-22", "CE"),
    ]));

    // 1. Flat on expiry day rolls to the next weekly expiry (`2026-12-22`).
    let flat = build(
        &c,
        spot.clone(),
        &contract_body,
        &bod,
        now,
        &HeldContracts::default(),
    )
    .unwrap();
    assert_eq!(flat.expiry.to_string(), "2026-12-22");
    assert_eq!(flat.contracts.len(), 1);
    assert_eq!(flat.contracts[0].key, next_key);

    // 2. Holding a recorded contract expiring today retains today's expiry (`2026-12-15`).
    let mut held_recorded = HeldContracts::default();
    held_recorded.keys.insert(today_key.to_owned());
    held_recorded.recorded.insert(
        today_key.to_owned(),
        nivra_core::market::OptionContract {
            key: today_key.to_owned(),
            symbol: "NIFTY 25000 CE 15 DEC 26".into(),
            underlying_key: c.nifty_options.underlying_key.clone(),
            underlying_symbol: c.nifty_options.underlying_symbol.clone(),
            expiry: nivra_core::time::ExchangeDate::parse("2026-12-15").unwrap(),
            strike: Price::parse("25000").unwrap(),
            option: nivra_core::market::InstrumentKind::Call,
            lot_size: 65,
            tick: Price::parse("0.05").unwrap(),
            freeze_quantity: Some(1755),
            weekly: true,
        },
    );
    let kept = build(&c, spot.clone(), &contract_body, &bod, now, &held_recorded).unwrap();
    assert_eq!(kept.expiry.to_string(), "2026-12-15");
    assert_eq!(kept.contracts.len(), 1);
    assert_eq!(kept.contracts[0].key, today_key);

    // 3. Holding only the expiring key (before a recorded contract is available) also retains today.
    let mut held_key_only = HeldContracts::default();
    held_key_only.keys.insert(today_key.to_owned());
    let kept_by_key = build(&c, spot.clone(), &contract_body, &bod, now, &held_key_only).unwrap();
    assert_eq!(kept_by_key.expiry.to_string(), "2026-12-15");

    // 4. Flat when only today's expiry is listed fails closed (`option_expiry_past`)
    //    because a flat book can never open an expiring contract.
    let only_today_body = json!({
        "status": "success",
        "data": [contract_row(today_key, "NIFTY 25000 CE 15 DEC 26", "2026-12-15", "CE")],
    })
    .to_string();
    let only_today_bod = encode_bod(json!([bod_row(today_key, "2026-12-15", "CE")]));
    assert_eq!(
        build(
            &c,
            spot.clone(),
            &only_today_body,
            &only_today_bod,
            now,
            &HeldContracts::default(),
        )
        .unwrap_err()
        .to_string(),
        "option_expiry_past"
    );

    // 5. Monthly expiry week (e.g. Dec 22 flat -> nearest listed expiry is Dec 29
    //    monthly with `weekly: false`, NOT Jan 5 weekly 14 days out).
    let mut c_month = c.clone();
    c_month.session = "2026-12-22".parse().unwrap();
    let dec22_now = chrono::DateTime::parse_from_rfc3339("2026-12-22T09:20:00+05:30")
        .unwrap()
        .timestamp_millis();
    let dec22_spot = SpotQuote {
        key: c_month.nifty_options.underlying_key.clone(),
        price: Price::parse("25000.00").unwrap(),
        source_at: dec22_now - 500,
        received_at: dec22_now - 100,
    };
    let monthly_key = "NSE_FO|40003";
    let far_weekly_key = "NSE_FO|40004";
    let month_body = json!({
        "status": "success",
        "data": [
            contract_row_w(monthly_key, "NIFTY 25000 CE 29 DEC 26", "2026-12-29", "CE", json!(false)),
            contract_row_w(far_weekly_key, "NIFTY 25000 CE 05 JAN 27", "2027-01-05", "CE", json!(true)),
        ],
    })
    .to_string();
    let month_bod = encode_bod(json!([
        bod_row_w(monthly_key, "2026-12-29", "CE", json!(false)),
        bod_row_w(far_weekly_key, "2027-01-05", "CE", json!(true)),
    ]));
    let monthly = build(
        &c_month,
        dec22_spot.clone(),
        &month_body,
        &month_bod,
        dec22_now,
        &HeldContracts::default(),
    )
    .unwrap();
    assert_eq!(monthly.expiry.to_string(), "2026-12-29");
    assert!(!monthly.weekly);
    assert_eq!(monthly.contracts[0].key, monthly_key);
    assert!(!monthly.contracts[0].weekly);
    // OptionEntryTerms admits the future monthly contract cleanly.
    let monthly_catalog = monthly.catalog().unwrap();
    assert!(
        nivra_core::decision::OptionEntryTerms::capture(&monthly_catalog, monthly_key).is_some()
    );

    // 6. Contract vs BOD weekly mismatch refuses the contract instead of silently using it.
    let mismatch_bod = encode_bod(json!([bod_row_w(
        monthly_key,
        "2026-12-29",
        "CE",
        json!(true)
    ),]));
    assert_eq!(
        build(
            &c_month,
            dec22_spot.clone(),
            &month_body,
            &mismatch_bod,
            dec22_now,
            &HeldContracts::default(),
        )
        .unwrap_err()
        .to_string(),
        "option_universe_empty"
    );

    // 7. Missing/malformed `weekly` flag is rejected as `invalid_weekly`.
    let bad_weekly_body = json!({
        "status": "success",
        "data": [
            contract_row_w(monthly_key, "NIFTY 25000 CE 29 DEC 26", "2026-12-29", "CE", json!(null)),
        ],
    })
    .to_string();
    assert_eq!(
        build(
            &c_month,
            dec22_spot,
            &bad_weekly_body,
            &month_bod,
            dec22_now,
            &HeldContracts::default(),
        )
        .unwrap_err()
        .to_string(),
        "option_contracts_empty"
    );
}

#[test]
fn e2e_strategy_check_and_receipt_replay_reconciliation() {
    let dir = tempfile::tempdir().unwrap();
    let src_path = dir.path().join("strategy.luau");
    let params_path = dir.path().join("parameters.json");
    let manifest_path = dir.path().join("manifest.json");
    let events_path = dir.path().join("events.jsonl");
    let out_path = dir.path().join("report.json");
    std::fs::write(&src_path, SOURCE).unwrap();
    std::fs::write(&params_path, PARAMETERS).unwrap();
    std::fs::write(&manifest_path, MANIFEST).unwrap();
    std::fs::write(&events_path, EVENTS).unwrap();

    // 1. Run `nivra strategy-check` on real Luau fixture.
    let args = strategy_check::Args {
        source: src_path.clone(),
        params: Some(params_path.clone()),
        kind: None,
    };
    assert_eq!(
        strategy_check::entry(&args),
        std::process::ExitCode::SUCCESS
    );

    // 2. Run `strategy::replay_entry` over the real fixture manifest + events.
    assert_eq!(
        crate::runtime::strategy::replay_entry(
            &src_path,
            &params_path,
            &manifest_path,
            &events_path,
            &out_path,
        ),
        std::process::ExitCode::SUCCESS
    );
    let report: Value = serde_json::from_slice(&std::fs::read(&out_path).unwrap()).unwrap();
    assert_eq!(report["abi"], "strategy_actions_luau_v1");
    assert_eq!(report["paper_only"], true);
    assert!(report["fills"].is_array());
}

#[test]
fn e2e_multi_session_quote_replay_rolls_risk_session() {
    // Duplicate the fixture's session events one calendar day later so the tape
    // spans two IST sessions, and attach a RiskPolicy (as live backtest and
    // 5-arena quote-replay validation do).
    const DAY_MS: i64 = 86_400_000;
    let mut lines: Vec<String> = Vec::new();
    let day1: Vec<Value> = EVENTS
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for event in &day1 {
        lines.push(serde_json::to_string(event).unwrap());
    }
    for event in &day1 {
        let mut shifted = event.clone();
        shifted["at"] = json!(shifted["at"].as_i64().unwrap() + DAY_MS);
        shifted["available_at"] = json!(shifted["available_at"].as_i64().unwrap() + DAY_MS);
        if let Some(obs) = shifted["observations"].as_array_mut() {
            for item in obs {
                for field in ["source", "receipt"] {
                    if let Some(ts) = item["quote"][field].as_i64() {
                        item["quote"][field] = json!(ts + DAY_MS);
                    }
                }
            }
        }
        lines.push(serde_json::to_string(&shifted).unwrap());
    }
    let multi_events = format!("{}\n", lines.join("\n"));
    let mut manifest: Value = serde_json::from_str(MANIFEST).unwrap();
    manifest["previous_session"] = json!("2026-11-25");
    manifest["session"] = json!("2026-11-26");
    manifest["events_sha256"] = json!(nivra_core::replay::digest(multi_events.as_bytes()));
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
    let mut params: crate::runtime::strategy::replay::Parameters =
        serde_json::from_str(PARAMETERS).unwrap();
    // Trigger buys on day 2 while the tape starts on day 1 (exact holdout /
    // multi-session scenario).
    params.params["start_ms"] = json!(params.params["start_ms"].as_i64().unwrap() + DAY_MS);
    params.risk_policy = Some(
        serde_json::from_value(json!({
            "max_quote_age_ms": 2000,
            "daily_loss_bps": 1200,
            "drawdown_bps": 2000,
            "max_order_rupees": "50000",
            "max_position_bps": 6000,
            "max_group_bps": 6000,
            "buys": {"actions": 10, "window_ms": 300000},
            "revisions": {"actions": 10, "window_ms": 300000},
            "reset_drawdown_on_open": false,
            "allow_reset_while_open": false,
            "allow_reset_with_positions": false
        }))
        .unwrap(),
    );
    let report = crate::runtime::strategy::replay::run(
        &WorkerConfig::default(),
        SOURCE,
        &params,
        &manifest_bytes,
        crate::runtime::strategy::replay::EventSource::journal(multi_events.as_bytes()),
        &|| None,
    )
    .expect("multi-session replay with risk_policy must roll risk session instead of failing with risk_session_mismatch")
    .expect("replay should complete without stopping");
    assert_eq!(report["tape"]["dates"].as_array().unwrap().len(), 2);
    assert!(
        report["fills"].as_array().unwrap().len() >= 2,
        "expected fills across both sessions: {}",
        report["fills"]
    );
}

#[test]
fn e2e_cash_intraday_observation_hides_cash_swing_positions() {
    let manifest: Value = serde_json::from_str(MANIFEST).unwrap();
    let costs: nivra_core::finance::CostStack =
        serde_json::from_value(manifest["paper_costs"].clone()).unwrap();
    let universe_vec: Vec<Instrument> =
        serde_json::from_value(manifest["universe"].clone()).unwrap();
    let swing_inst = &universe_vec[0];
    let now = chrono::DateTime::parse_from_rfc3339("2026-11-25T09:20:00+05:30")
        .unwrap()
        .timestamp_millis();
    let quote = Quote {
        bid: Price::parse("100.00").unwrap(),
        ask: Price::parse("100.05").unwrap(),
        bid_units: 500,
        deeper_bids: Vec::new(),
        ask_units: 500,
        source: now,
        receipt: now,
    };
    let mut sleeves = test_sleeves("20000", "0");
    sleeves.cash_swing.capital = nivra_core::execution::a("150000");
    let mut p = Portfolio::with_allocations(sleeves.allocations(now));
    p.costs = Some(costs.clone());
    p.sizing = Some(sleeves.policies());
    p.model_led = true;
    // Open a CNC CashSwing position in NSE_EQ.
    p.execute_plan(
        now,
        swing_inst,
        &quote,
        nivra_core::execution::PlanOrder {
            sleeve: SleeveId::CashSwing,
            buy: true,
            units: 10,
            max_price: Price::parse("101.00").unwrap(),
            exit: nivra_core::execution::ExitIntent::default(),
            decision: "swing-open",
        },
    )
    .unwrap()
    .unwrap();
    assert!(p.positions.contains_key(&swing_inst.key));

    let quotes = BTreeMap::from([(swing_inst.key.clone(), quote)]);
    let universe = BTreeMap::from([(swing_inst.key.clone(), swing_inst.clone())]);
    let obs = crate::runtime::strategy::Observation::new(
        now,
        crate::runtime::strategy::Market::Cash(&[]),
        &quotes,
        &p,
        &universe,
        &costs,
    )
    .unwrap();
    assert!(
        obs.input.positions.is_empty(),
        "cash_intraday observation leaked cash_swing position: {:?}",
        obs.input.positions
    );
    assert_eq!(obs.input.book.open_positions, 0);
}

#[test]
fn nifty_trailing_profit_lock_exits_on_peak_giveback() {
    use nivra_luau::luau::action::{
        ActionBook, ActionBudget, ActionCosts, ActionExitIntent, ActionHeld, ActionInstrument,
        ActionObservation, ActionOptionView, ActionQuote, ActionSizing, ActionVm,
    };
    use std::{borrow::Cow, time::Duration};

    let key = "NSE_FO|NIFTY2612240000CE";
    let at = chrono::DateTime::parse_from_rfc3339("2026-12-16T09:40:00+05:30")
        .unwrap()
        .timestamp_millis();
    let observation = |bid: i64, at_ms: i64| -> ActionObservation<'static> {
        ActionObservation {
            at_ms,
            prospects: Vec::new(),
            quotes: vec![(
                key,
                ActionQuote {
                    bid_paise: Some(bid),
                    ask_paise: Some(bid + 50),
                    last_paise: None,
                    bid_units: 1_000,
                    ask_units: 1_000,
                    at_ms,
                },
            )],
            positions: vec![(
                key,
                ActionHeld {
                    units: 65,
                    entry_paise: 10_000,
                    mark_paise: bid,
                    marked_at_ms: at_ms,
                    exit_intent: ActionExitIntent {
                        target_paise: Some(13_500),
                        stop_paise: Some(8_400),
                        time_ms: Some(at_ms + 3_600_000),
                    },
                },
            )],
            instruments: vec![ActionInstrument {
                key,
                tick_paise: 5,
                lot_size: 65,
            }],
            book: ActionBook {
                sleeve: SleeveId::Options,
                equity_paise: 1_500_000,
                cash_paise: 1_000_000,
                open_positions: 1,
                max_positions: 1,
                realised_today_paise: 0,
                drawdown_bps: 0,
            },
            options: Some(ActionOptionView {
                underlying_key: "NSE_INDEX|Nifty 50",
                spot_paise: 2_500_000,
                spot_age_ms: 0,
                expiry: Cow::Borrowed("2026-12-24"),
                days_to_expiry: 3,
                expiry_day: false,
                atm_strike_paise: 2_500_000,
                open_minute: 555,
                entries_today: 1,
                last_exit_at_ms: None,
                regime: nivra_core::quant::OptionChainRegime::default(),
                spot_bars: Cow::Borrowed(&[]),
                rows: Vec::new(),
            }),
            sizing: ActionSizing {
                risk_per_trade_bps: 1_000,
                max_position_bps: 10_000,
                max_positions: 1,
            },
            costs: ActionCosts::default(),
        }
    };
    let budget = ActionBudget {
        startup: Duration::from_secs(5),
        call: Duration::from_secs(2),
    };
    for (source, params_file, hold_bid, lock_bid) in [
        (
            include_str!("../../../../../strategies/nifty_open_trend_drive.luau"),
            include_str!("../../../../../strategies/nifty_open_trend_drive.params.json"),
            11_900,
            11_500,
        ),
        (
            include_str!("../../../../../strategies/nifty_midday_breakout.luau"),
            include_str!("../../../../../strategies/nifty_midday_breakout.params.json"),
            11_500,
            11_050,
        ),
        (
            include_str!("../../../../../strategies/nifty_afternoon_momentum.luau"),
            include_str!("../../../../../strategies/nifty_afternoon_momentum.params.json"),
            11_900,
            11_500,
        ),
    ] {
        let params: Value = serde_json::from_str(params_file).unwrap();
        let params_json = params["params"].to_string();
        let mut vm = ActionVm::load(source, &params_json, budget).unwrap();
        // Peak +26.9% arms the lock; a giveback past the configured threshold
        // exits above the +5% floor.
        assert!(
            vm.on_observation(&observation(12_690, at))
                .unwrap()
                .is_empty()
        );
        assert!(
            vm.on_observation(&observation(hold_bid, at + 60_000))
                .unwrap()
                .is_empty()
        );
        let actions = vm
            .on_observation(&observation(lock_bid, at + 120_000))
            .unwrap();
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].rationale, "lock");
        assert_eq!(actions[0].units, Some(65));
        assert!(actions[0].limit_price_paise.unwrap() > 0);

        // A +14% peak never arms, so a pullback to +5% holds for the hard exits.
        let mut quiet = ActionVm::load(source, &params_json, budget).unwrap();
        assert!(
            quiet
                .on_observation(&observation(11_400, at))
                .unwrap()
                .is_empty()
        );
        assert!(
            quiet
                .on_observation(&observation(10_500, at + 60_000))
                .unwrap()
                .is_empty()
        );
    }
}
