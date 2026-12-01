//! The paper risk gate at its real entry points: the portfolio's execution
//! gate, its session roll, a restart and the shared replay runner.
//!
//! The policy is explicit everywhere. A book or a replay that names no policy
//! keeps the legacy gate with no risk limit and a byte-identical book.

use chrono::NaiveDate;
use nivra_core::execution::{
    BidLevel, ExitIntent, ExitReason, Instrument, Portfolio, Quote, Refusal, a,
};
use nivra_core::finance::{CostStack, Price};
use nivra_core::replay;
use nivra_core::risk::{RateLimit, RiskMode, RiskPolicy, RiskRefusal};
use nivra_core::sleeve::{Allocation, Sleeve};
use nivra_core::time::ExchangeDate;
use std::collections::BTreeMap;

/// 2026-11-19 11:00 IST, inside the cash session.
const AT: i64 = 1_795_066_200_000;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

fn price(text: &str) -> Price {
    Price::parse(text).unwrap()
}

fn day(text: &str) -> ExchangeDate {
    ExchangeDate::parse(text).unwrap()
}

fn session(text: &str) -> NaiveDate {
    NaiveDate::parse_from_str(text, "%Y-%m-%d").unwrap()
}

fn zero_costs() -> CostStack {
    serde_json::from_str(include_str!("../../../fixtures/paper-costs-zero.json")).unwrap()
}

/// A policy with small caps, so every limit is reachable in a fixture book.
fn policy() -> RiskPolicy {
    RiskPolicy {
        max_quote_age_ms: 1_500,
        daily_loss_bps: 500,
        drawdown_bps: 100,
        sleeve_loss_bps: 500,
        max_order_rupees: a("2000"),
        max_position_bps: 4_000,
        max_group_bps: 8_000,
        buys: RateLimit {
            actions: 2,
            window_ms: 60_000,
        },
        revisions: RateLimit {
            actions: 1,
            window_ms: 60_000,
        },
        trail_bps: None,
        groups: BTreeMap::new(),
        reset_drawdown_on_open: false,
    }
}

fn instrument(key: &str) -> Instrument {
    Instrument {
        key: format!("NSE_EQ|{key}"),
        symbol: key.into(),
        series: "EQ".into(),
        tick: price("0.05"),
        etf: false,
    }
}

/// A one-unit-wide quote exactly at `bid`, so depth never surprises a test.
fn quote(now: i64, bid: &str) -> Quote {
    Quote {
        bid: price(bid),
        ask: Price::try_from(
            price(bid)
                .amount()
                .checked_add(price("0.05").amount())
                .unwrap(),
        )
        .unwrap(),
        bid_units: 100,
        deeper_bids: Vec::new(),
        ask_units: 100,
        source: now,
        receipt: now,
    }
}

/// One tick's quotes, keyed as the execution engine reads them.
fn tape(now: i64, quotes: &[(&Instrument, &str)]) -> BTreeMap<String, Quote> {
    quotes
        .iter()
        .map(|(instrument, bid)| (instrument.key.clone(), quote(now, bid)))
        .collect()
}

fn book() -> Portfolio {
    let mut book = Portfolio::with_capital(a("5000"));
    book.costs = Some(zero_costs());
    book.attach_risk(policy(), day("2026-11-19")).unwrap();
    book
}

/// Buy ten units at 100 through the real gate and return the intent it kept.
fn buy(book: &mut Portfolio, now: i64, instrument: &Instrument, intent: ExitIntent) -> ExitIntent {
    let quote = quote(now, "100");
    book.execute_plan(
        now,
        instrument,
        &Quote {
            ask: price("100"),
            ..quote
        },
        true,
        10,
        price("100"),
        intent.clone(),
        "entry",
    )
    .unwrap()
    .unwrap();
    intent
}

#[test]
fn a_reducing_book_refuses_new_risk_and_still_exits() {
    let mut book = book();
    let (losing, trailing) = (instrument("AAA"), instrument("BBB"));
    buy(&mut book, AT, &losing, ExitIntent::default());
    buy(
        &mut book,
        AT,
        &trailing,
        ExitIntent {
            stop: Some(price("95")),
            ..ExitIntent::default()
        },
    );
    // The losing holding marks down past the drawdown limit, so the tick
    // latches REDUCING; the trailing hold is above its stop and stays.
    book.apply_at(
        session("2026-11-19"),
        AT + 1_000,
        &tape(AT + 1_000, &[(&losing, "93"), (&trailing, "96")]),
        &[],
    )
    .unwrap();
    assert_eq!(book.risk_mode(), RiskMode::Reducing);
    assert!(book.positions.contains_key(&trailing.key));
    // A new buy is refused by the latch, and no other check hides the reason.
    let other = instrument("CCC");
    let refusal = book
        .execute_plan(
            AT + 2_000,
            &other,
            &quote(AT + 2_000, "100"),
            true,
            5,
            price("101"),
            ExitIntent::default(),
            "entry",
        )
        .unwrap()
        .expect_err("refused");
    assert_eq!(refusal.reason, Refusal::RiskExposure(RiskRefusal::Reducing));
    assert_eq!(refusal.code(), "risk_reducing");
    // The legacy entry path is gated too: same tick, same refusal, no fill.
    let before = book.fills.len();
    book.apply_at(
        session("2026-11-19"),
        AT + 2_000,
        &tape(AT + 2_000, &[(&other, "100"), (&trailing, "96")]),
        std::slice::from_ref(&other),
    )
    .unwrap();
    assert_eq!(book.fills.len(), before);
    // A protective exit still runs under the latch: the trailing stop is hit
    // on the next tick and the sell commits.
    book.apply_at(
        session("2026-11-19"),
        AT + 3_000,
        &tape(AT + 3_000, &[(&trailing, "94")]),
        &[],
    )
    .unwrap();
    assert!(!book.positions.contains_key(&trailing.key));
    let exit = book.fills.last().expect("protective sell");
    assert!(!exit.buy);
    assert_eq!(exit.exit_reason, Some(ExitReason::Stop));
    // A planned sell of what is left is admitted too: risk blocks no exit.
    book.execute_plan(
        AT + 4_000,
        &losing,
        &quote(AT + 4_000, "93"),
        false,
        10,
        price("90"),
        ExitIntent::default(),
        "planned_exit",
    )
    .unwrap()
    .unwrap();
    assert!(!book.positions.contains_key(&losing.key));
    // A restart keeps the durable latch and the marked high-water mark. The
    // policy is runtime-only, so the host re-attaches it after loading.
    let high_water = book.risk.as_ref().unwrap().high_water;
    let body = serde_json::to_string(&book).unwrap();
    let mut reloaded: Portfolio = serde_json::from_str(&body).unwrap();
    assert!(reloaded.risk_policy.is_none());
    assert_eq!(reloaded.risk_mode(), RiskMode::Reducing);
    // The loaded latch still refuses new risk before the host re-attaches the
    // policy that owns it.
    let blocked = reloaded
        .execute_plan(
            AT + 5_000,
            &instrument("FFF"),
            &quote(AT + 5_000, "100"),
            true,
            5,
            price("101"),
            ExitIntent::default(),
            "entry",
        )
        .unwrap()
        .expect_err("a durable latch needs no policy to refuse");
    assert_eq!(blocked.code(), "risk_reducing");
    reloaded.attach_risk(policy(), day("2026-11-19")).unwrap();
    assert_eq!(reloaded.risk_mode(), RiskMode::Reducing);
    assert_eq!(reloaded.risk.as_ref().unwrap().high_water, high_water);
    assert_eq!(
        reloaded.risk.as_ref().unwrap().latch,
        book.risk.as_ref().unwrap().latch
    );
}

#[test]
fn a_revision_counts_only_when_it_raises_risk() {
    let mut book = book();
    let (losing, trailing) = (instrument("AAA"), instrument("BBB"));
    buy(&mut book, AT, &losing, ExitIntent::default());
    let entry = buy(
        &mut book,
        AT,
        &trailing,
        ExitIntent {
            stop: Some(price("95")),
            time: Some(AT + 1_800_000),
            ..ExitIntent::default()
        },
    );
    // One committed buy is one action.
    assert_eq!(book.risk.as_ref().unwrap().buys.len(), 2);
    // A later exit raises risk: the first is admitted and recorded.
    let later = ExitIntent {
        time: Some(AT + 3_600_000),
        ..entry.clone()
    };
    assert!(
        book.revise_exit(AT + 1_000, &trailing, &later, "later")
            .unwrap()
    );
    assert_eq!(book.risk.as_ref().unwrap().revisions.len(), 1);
    // The revision window is one action wide, so the next loosening waits.
    let later_still = ExitIntent {
        time: Some(AT + 5_400_000),
        ..entry.clone()
    };
    assert!(
        !book
            .revise_exit(AT + 2_000, &trailing, &later_still, "later_still")
            .unwrap()
    );
    // Tightening a stop or bringing an exit forward is never throttled.
    let tighter = ExitIntent {
        stop: Some(price("96")),
        ..entry.clone()
    };
    assert!(
        book.revise_exit(AT + 3_000, &trailing, &tighter, "tighter")
            .unwrap()
    );
    let sooner = ExitIntent {
        time: Some(AT + 60_000),
        ..ExitIntent::default()
    };
    assert!(
        book.revise_exit(AT + 4_000, &trailing, &sooner, "sooner")
            .unwrap()
    );
    // A sell that sweeps three displayed bid levels is one order and records
    // no buy or revision action.
    let mut sweep = quote(AT + 5_000, "100");
    sweep.bid_units = 2;
    sweep.deeper_bids = vec![
        BidLevel {
            price: price("99"),
            units: 4,
        },
        BidLevel {
            price: price("98"),
            units: 4,
        },
    ];
    book.execute_plan(
        AT + 5_000,
        &trailing,
        &sweep,
        false,
        10,
        price("90"),
        entry.clone(),
        "sweep",
    )
    .unwrap()
    .unwrap();
    assert_eq!(book.fills.iter().filter(|fill| !fill.buy).count(), 3);
    assert_eq!(book.risk.as_ref().unwrap().buys.len(), 2);
    assert_eq!(book.risk.as_ref().unwrap().revisions.len(), 1);
}

#[test]
fn a_session_roll_keeps_the_drawdown_and_resets_the_session() {
    let mut book = book();
    let losing = instrument("AAA");
    buy(&mut book, AT, &losing, ExitIntent::default());
    book.apply_at(
        session("2026-11-19"),
        AT + 1_000,
        &tape(AT + 1_000, &[(&losing, "93")]),
        &[],
    )
    .unwrap();
    assert_eq!(book.risk_mode(), RiskMode::Reducing);
    let high_water = book.risk.as_ref().unwrap().high_water;
    let close = book.cash.checked_add(book.exposure().unwrap()).unwrap();
    // The next session opens from the carried close: the daily and sleeve
    // baselines start again and the counters clear, while the drawdown latch
    // and its high-water mark stay until a reviewed reset.
    book.apply_at(
        session("2026-11-20"),
        AT + DAY_MS,
        &tape(AT + DAY_MS, &[(&losing, "93")]),
        &[],
    )
    .unwrap();
    let state = book.risk.as_ref().unwrap();
    assert_eq!(state.session, day("2026-11-20"));
    assert_eq!(state.baseline.realised, close);
    assert_eq!(state.high_water, high_water);
    assert!(state.latch.is_some());
    assert!(state.buys.is_empty() && state.revisions.is_empty());
    assert_eq!(book.risk_mode(), RiskMode::Reducing);
    assert_eq!(book.risk_report.unwrap().daily_loss, a("0"));
}

#[test]
fn a_capital_allocation_moves_the_baselines_in_one_call() {
    let mut book = book();
    book.allocate(Allocation {
        at_ms: AT,
        sleeve: Sleeve::Cash,
        amount: a("1000"),
        reason: "operator_deposit".into(),
    })
    .unwrap();
    assert_eq!(book.cash, a("6000"));
    let state = book.risk.as_ref().unwrap();
    assert_eq!(state.baseline.realised, a("6000"));
    assert_eq!(state.baseline.marked, Some(a("6000")));
    assert_eq!(state.sleeve_baselines[&Sleeve::Cash].realised, a("6000"));
    assert_eq!(state.high_water, a("6000"));
    // The deposit is not this session's profit.
    book.apply_at(session("2026-11-19"), AT + 1_000, &BTreeMap::new(), &[])
        .unwrap();
    let report = book.risk_report.expect("evaluated");
    assert_eq!(report.daily_loss, a("0"));
    assert_eq!(report.mode, RiskMode::Active);
    // A refused move leaves the ledger and the baselines untouched.
    let before = book.clone();
    assert!(
        book.allocate(Allocation {
            at_ms: AT,
            sleeve: Sleeve::Cash,
            amount: a("0"),
            reason: "operator_deposit".into(),
        })
        .is_err()
    );
    assert_eq!(book, before);
}

#[test]
fn a_book_that_adopts_the_policy_counts_no_past_loss() {
    // A legacy journal: no policy, no risk state, and a realised loss already
    // taken. It still reads, because both fields are optional.
    let mut book = Portfolio::with_capital(a("5000"));
    book.costs = Some(zero_costs());
    let held = instrument("AAA");
    buy(&mut book, AT, &held, ExitIntent::default());
    book.execute_plan(
        AT + 1_000,
        &held,
        &quote(AT + 1_000, "80"),
        false,
        10,
        price("70"),
        ExitIntent::default(),
        "cut",
    )
    .unwrap()
    .unwrap();
    assert_eq!(book.cash, a("4800"));
    assert!(book.risk.is_none());
    assert_eq!(book.risk_mode(), RiskMode::Active);
    let body = serde_json::to_string(&book).unwrap();
    assert!(!body.contains("\"risk\""));
    let mut reloaded: Portfolio = serde_json::from_str(&body).unwrap();
    assert!(reloaded.risk.is_none());
    // Adopting the policy opens on the book as it stands: 4800, not the 5000
    // capital, so the 200 already lost is not read as today's loss.
    let mut adopting = policy();
    adopting.daily_loss_bps = 300;
    reloaded.attach_risk(adopting, day("2026-11-19")).unwrap();
    reloaded
        .apply_at(session("2026-11-19"), AT + 2_000, &BTreeMap::new(), &[])
        .unwrap();
    assert_eq!(reloaded.risk_mode(), RiskMode::Active);
    let state = reloaded.risk.as_ref().unwrap();
    assert_eq!(state.baseline.realised, a("4800"));
}

#[test]
fn a_replay_applies_the_policy_it_declares() {
    let data = replay::example();
    let events = data["events"].as_str().expect("events").as_bytes().to_vec();
    let mut manifest = data["manifest"].clone();
    let run = |manifest: &serde_json::Value| {
        let bytes = serde_json::to_vec(manifest).unwrap();
        replay::evaluate(&bytes, &events, || true).unwrap()
    };
    // No declared policy keeps the declared legacy semantics: no risk state is
    // opened and no limit is evaluated.
    let legacy = run(&manifest);
    assert_eq!(legacy.report.risk_policy, None);
    assert!(legacy.report.portfolio.risk.is_none());
    assert!(legacy.report.portfolio.risk_report.is_none());
    // An explicit policy is the one reported and the one the same engine
    // applies through the same entry point.
    let gate = RiskPolicy {
        max_order_rupees: a("1"),
        ..policy()
    };
    manifest["risk"] = serde_json::to_value(&gate).unwrap();
    let gated = run(&manifest);
    assert_eq!(gated.report.risk_policy, Some(gate.clone()));
    let state = gated.report.portfolio.risk.as_ref().expect("risk state");
    assert_eq!(state.session, day("2026-10-16"));
    assert_eq!(state.baseline.realised, a("5000"));
    let report = gated.report.portfolio.risk_report.expect("evaluated");
    assert_eq!(report.mode, RiskMode::Active);
    assert_eq!(report.coverage, nivra_core::risk::Coverage::Complete);
    assert_eq!(gated.engine_hash, legacy.engine_hash);
    // A policy the executable limit cannot honour is refused, never widened.
    // The contract validation reports it as a rejected replay contract.
    let mut widened = manifest.clone();
    widened["risk"]["max_quote_age_ms"] = serde_json::json!(9_000);
    assert!(matches!(
        replay::evaluate(&serde_json::to_vec(&widened).unwrap(), &events, || true),
        Err(replay::Error::Contract)
    ));
}

#[test]
fn a_trailing_stop_ratchets_up_and_feeds_the_exit() {
    let mut book = book();
    let trailing = RiskPolicy {
        trail_bps: Some(300),
        ..policy()
    };
    book.attach_risk(trailing, day("2026-11-19")).unwrap();
    let held = instrument("AAA");
    buy(
        &mut book,
        AT,
        &held,
        ExitIntent {
            stop: Some(price("90")),
            ..ExitIntent::default()
        },
    );
    // A rising fresh bid trails the stop up: 300 bps below 100 is 97.
    book.apply_at(
        session("2026-11-19"),
        AT + 1_000,
        &tape(AT + 1_000, &[(&held, "100")]),
        &[],
    )
    .unwrap();
    assert_eq!(
        book.positions[&held.key].exit_intent.as_ref().unwrap().stop,
        Some(price("97"))
    );
    // A falling bid never loosens the trail, and the stop still exits through
    // the same latched exit path.
    book.apply_at(
        session("2026-11-19"),
        AT + 2_000,
        &tape(AT + 2_000, &[(&held, "96")]),
        &[],
    )
    .unwrap();
    assert!(!book.positions.contains_key(&held.key));
    assert_eq!(
        book.fills.last().expect("stop exit").exit_reason,
        Some(ExitReason::Stop)
    );
}

#[test]
fn copyable_paper_defaults_fit_configured_sleeves_and_real_lots() {
    use nivra_core::execution::{Refusal, Refused};
    use nivra_core::finance::FeeSchedule;
    use nivra_core::market::{
        InstrumentKind, MAX_FINANCIAL_AGE_MS, OptionCatalog, OptionContract, Segment,
    };
    use nivra_core::sleeve::{HoldingRisk, SizingInput, SleeveConfigs, size};

    let fragment: serde_json::Value =
        serde_json::from_str(include_str!("../../../packaging/rust/risk.fragment.json")).unwrap();
    let policy: RiskPolicy = serde_json::from_value(fragment["risk"].clone()).unwrap();
    policy.validate().unwrap();
    assert_eq!(policy.quote_limit_ms(), MAX_FINANCIAL_AGE_MS);

    let mut wider = policy.clone();
    wider.max_quote_age_ms = MAX_FINANCIAL_AGE_MS + 1;
    assert_eq!(
        wider.validate().unwrap_err().to_string(),
        "risk_quote_limit_widened"
    );

    let example: serde_json::Value = serde_json::from_str(include_str!(
        "../../../packaging/rust/paper-current.example.json"
    ))
    .unwrap();
    let cash_costs: CostStack = serde_json::from_value(example["paper_costs"].clone()).unwrap();
    let fo_costs: CostStack =
        serde_json::from_value(example["paper_costs_by_segment"]["NSE_FO"].clone()).unwrap();

    let sleeves: SleeveConfigs = serde_json::from_value(serde_json::json!({
        "cash": {
            "capital": "10000",
            "risk_per_trade_bps": 50,
            "max_position_bps": 4000,
            "max_positions": 3,
            "min_order_rupees": "200"
        },
        "options": {
            "capital": "15000",
            "risk_per_trade_bps": 3000,
            "max_position_bps": 10000,
            "max_positions": 1,
            "min_order_rupees": "200"
        }
    }))
    .unwrap();
    sleeves.validate(a("25000")).unwrap();
    let mut book = Portfolio::with_allocations(sleeves.allocations(AT));
    book.costs = Some(cash_costs.clone());
    book.fee_schedule =
        Some(FeeSchedule::new(cash_costs.clone()).with_segment(Segment::NseFo, fo_costs.clone()));
    book.sizing = Some(sleeves.policies());
    book.attach_risk(policy.clone(), day("2026-11-19")).unwrap();
    assert_eq!(book.risk_mode(), RiskMode::Active);

    // Cash equity (lot size = 1): 10 shares at 250 = 2,500 fits both the 10k cash sleeve and risk caps.
    let equity = instrument("INE002A01018");
    let eq_intent = ExitIntent {
        target: Some(price("270")),
        stop: Some(price("245")),
        time: None,
    };
    let eq_units = size(
        &sleeves.policies().cash,
        &SizingInput {
            sleeve_equity: a("10000"),
            sleeve_cash: a("10000"),
            open_positions: 0,
            opens_position: true,
            held_value: a("0"),
            held_risk: HoldingRisk::default(),
            tick: price("0.05"),
            max_price: price("251"),
            stop: price("245"),
            ask_units: 100,
            lot: 1,
            costs: &cash_costs,
            class: nivra_core::finance::CostClass::Equity,
            conviction: a("1"),
        },
        None,
    )
    .unwrap()
    .unwrap();
    assert!((1..=16).contains(&eq_units));
    book.execute_plan(
        AT,
        &equity,
        &Quote {
            bid: price("249.95"),
            ask: price("250"),
            bid_units: 100,
            deeper_bids: Vec::new(),
            ask_units: 100,
            source: AT,
            receipt: AT,
        },
        true,
        eq_units,
        price("251"),
        eq_intent,
        "eq-1",
    )
    .unwrap()
    .unwrap();

    // Nifty option (lot size = 65): 1 lot at 200 = 13,000 fits the 15k options sleeve and risk caps.
    let nifty = Instrument {
        key: "NSE_FO|58743".into(),
        symbol: "NIFTY 25000 CE".into(),
        series: "OPTIDX".into(),
        tick: price("0.05"),
        etf: false,
    };
    let catalog = OptionCatalog::try_new(
        day("2026-11-19"),
        "NSE_INDEX|Nifty 50",
        "NIFTY",
        day("2026-11-26"),
        price("25000"),
        [OptionContract {
            key: nifty.key.clone(),
            symbol: nifty.symbol.clone(),
            underlying_key: "NSE_INDEX|Nifty 50".into(),
            underlying_symbol: "NIFTY".into(),
            expiry: day("2026-11-26"),
            strike: price("25000"),
            option: InstrumentKind::Call,
            lot_size: 65,
            tick: price("0.05"),
            freeze_quantity: Some(1800),
            weekly: true,
        }],
    )
    .unwrap();
    book.options = Some(catalog.clone());
    let opt_intent = ExitIntent {
        target: Some(price("260")),
        stop: Some(price("140")),
        time: None,
    };
    let opt_units = size(
        &sleeves.policies().options,
        &SizingInput {
            sleeve_equity: a("15000"),
            sleeve_cash: a("15000"),
            open_positions: 0,
            opens_position: true,
            held_value: a("0"),
            held_risk: HoldingRisk::default(),
            tick: price("0.05"),
            max_price: price("201"),
            stop: price("140"),
            ask_units: 650,
            lot: 65,
            costs: &fo_costs,
            class: nivra_core::finance::CostClass::Option,
            conviction: a("1"),
        },
        None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(opt_units, 65);
    let opt_quote = Quote {
        bid: price("199.95"),
        ask: price("200"),
        bid_units: 650,
        deeper_bids: Vec::new(),
        ask_units: 650,
        source: AT + 100,
        receipt: AT + 100,
    };
    // Normal 1-lot option entry (65 * 200 = 13,000) succeeds with Upstox NSE_FO costs.
    book.execute_plan(
        AT + 100,
        &nifty,
        &opt_quote,
        true,
        opt_units,
        price("201"),
        opt_intent,
        "opt-1",
    )
    .unwrap()
    .unwrap();
    assert_eq!(book.risk_mode(), RiskMode::Active);

    // One ordinary cash stop-out stays active, whereas losing > 20% of the 15k
    // options sleeve (> 3,000) latches REDUCING.
    let eq_stop_only = tape(AT + 500, &[(&equity, "245"), (&nifty, "199.95")]);
    book.apply_at(session("2026-11-19"), AT + 500, &eq_stop_only, &[])
        .unwrap();
    assert_eq!(book.positions.len(), 1);
    assert_eq!(book.risk_mode(), RiskMode::Active);

    let opt_stop_exit = tape(AT + 600, &[(&nifty, "140")]);
    book.apply_at(session("2026-11-19"), AT + 600, &opt_stop_exit, &[])
        .unwrap();
    assert!(book.positions.is_empty());
    assert_eq!(book.risk_mode(), RiskMode::Reducing);

    // Even if options cash has headroom above 15,000, the per-order cap refuses
    // a 2-lot Nifty order above max_order_rupees (15,000).
    let mut headroom = Portfolio::with_allocations(vec![
        Allocation {
            sleeve: Sleeve::Cash,
            amount: a("10000"),
            at_ms: AT,
            reason: "initial".into(),
        },
        Allocation {
            sleeve: Sleeve::Options,
            amount: a("20000"),
            at_ms: AT,
            reason: "initial".into(),
        },
    ]);
    headroom.costs = Some(cash_costs.clone());
    headroom.fee_schedule =
        Some(FeeSchedule::new(cash_costs).with_segment(Segment::NseFo, fo_costs));
    headroom.options = Some(catalog);
    headroom.attach_risk(policy, day("2026-11-19")).unwrap();
    assert!(matches!(
        headroom
            .execute_plan(
                AT + 100,
                &nifty,
                &Quote {
                    bid: price("119.95"),
                    ask: price("120"),
                    bid_units: 650,
                    deeper_bids: Vec::new(),
                    ask_units: 650,
                    source: AT + 100,
                    receipt: AT + 100,
                },
                true,
                130,
                price("121"),
                ExitIntent {
                    target: Some(price("150")),
                    stop: Some(price("90")),
                    time: None,
                },
                "opt-oversized",
            )
            .unwrap(),
        Err(Refused {
            reason: Refusal::RiskExposure(RiskRefusal::OrderNotional),
            ..
        })
    ));
}

/// The exchange freezes option orders above a contract's freeze quantity. The
/// paper gate refuses the whole order with an explicit code instead of filling
/// units past the freeze.
#[test]
fn an_option_order_above_the_contract_freeze_quantity_is_refused() {
    use nivra_core::market::{InstrumentKind, NiftyOptionMandate, OptionCatalog, OptionContract};

    let nifty = Instrument {
        key: "NSE_FO|58743".into(),
        symbol: "NIFTY 25000 CE".into(),
        series: "OPTIDX".into(),
        tick: price("0.05"),
        etf: false,
    };
    let contract = OptionContract {
        key: nifty.key.clone(),
        symbol: nifty.symbol.clone(),
        underlying_key: "NSE_INDEX|Nifty 50".into(),
        underlying_symbol: "NIFTY".into(),
        expiry: day("2026-11-26"),
        strike: price("25000"),
        option: InstrumentKind::Call,
        lot_size: 65,
        tick: price("0.05"),
        freeze_quantity: Some(130),
        weekly: true,
    };
    let mandate = NiftyOptionMandate {
        underlying_key: "NSE_INDEX|Nifty 50",
        underlying_symbol: "NIFTY",
    };
    assert!(mandate.underlying_symbol == "NIFTY");
    let mut book = Portfolio::with_allocations(vec![Allocation {
        sleeve: Sleeve::Options,
        amount: a("100000"),
        at_ms: AT,
        reason: "initial".into(),
    }]);
    book.costs = Some(zero_costs());
    book.options = Some(
        OptionCatalog::try_new(
            day("2026-11-19"),
            "NSE_INDEX|Nifty 50",
            "NIFTY",
            day("2026-11-26"),
            price("25000"),
            [contract],
        )
        .unwrap(),
    );
    let quote = Quote {
        bid: price("99.95"),
        ask: price("100"),
        bid_units: 650,
        deeper_bids: Vec::new(),
        ask_units: 650,
        source: AT,
        receipt: AT,
    };
    let exit = ExitIntent {
        target: Some(price("130")),
        stop: Some(price("70")),
        time: None,
    };
    let refusal = book
        .execute_plan(
            AT,
            &nifty,
            &quote,
            true,
            195,
            price("100"),
            exit.clone(),
            "opt-1",
        )
        .unwrap()
        .unwrap_err();
    assert_eq!(refusal.code(), "option_freeze_quantity");
    // A lot that fits the freeze still fills.
    assert!(
        book.execute_plan(AT, &nifty, &quote, true, 130, price("100"), exit, "opt-2")
            .unwrap()
            .is_ok()
    );
    assert_eq!(book.positions[&nifty.key].units, 130);
}
