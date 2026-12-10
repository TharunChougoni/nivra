//! Unit tests with explicit fixture policy. Deployment numbers are chosen
//! later, against the configured sleeves and real lot sizes.

use super::*;
use crate::book::RiskScope;
use crate::execution::{ExitIntent, Quote};
use crate::finance::{Amount, Price};
use crate::sleeve::{Allocation, SleeveLimits};
use crate::time::ExchangeDate;
use std::collections::{BTreeMap, BTreeSet};

/// 2026-11-30 10:00 IST, inside the exchange session.
const AT: i64 = 1_796_013_000_000;
/// 2026-12-01 10:00 IST, the next session.
const NEXT: i64 = 1_796_099_400_000;

fn a(text: &str) -> Amount {
    Amount::parse(text).unwrap()
}

fn p(text: &str) -> Price {
    Price::parse(text).unwrap()
}

fn day(text: &str) -> ExchangeDate {
    ExchangeDate::parse(text).unwrap()
}

fn fixture() -> RiskPolicy {
    RiskPolicy {
        max_quote_age_ms: 1_500,
        daily_loss_bps: 200,
        drawdown_bps: 500,
        sleeves: limits(400),
        max_order_rupees: a("5000"),
        max_position_bps: 4000,
        max_group_bps: 6000,
        buys: RateLimit {
            actions: 3,
            window_ms: 60_000,
        },
        revisions: RateLimit {
            actions: 2,
            window_ms: 60_000,
        },
        trail_bps: Some(300),
        groups: BTreeMap::from([(
            "banking".into(),
            BTreeSet::from(["NSE_EQ|AAA".into(), "NSE_EQ|BBB".into()]),
        )]),
        reset_drawdown_on_open: false,
        allow_reset_while_open: false,
        allow_reset_with_positions: false,
    }
}

/// Every sleeve's session loss limit at `loss_bps` (none for swing), and a
/// drawdown limit no fixture reaches.
fn limits(loss_bps: u32) -> SleeveLimits {
    SleeveLimits(BTreeMap::from([
        (SleeveId::Options, (Some(loss_bps), 10_000)),
        (SleeveId::CashIntraday, (Some(loss_bps), 10_000)),
        (SleeveId::CashSwing, (None, 10_000)),
    ]))
}

fn state() -> RiskState {
    let allocations = [
        Allocation {
            at_ms: AT,
            sleeve: SleeveId::CashIntraday,
            amount: a("80000"),
            reason: "config_sleeves".into(),
        },
        Allocation {
            at_ms: AT,
            sleeve: SleeveId::Options,
            amount: a("20000"),
            reason: "config_sleeves".into(),
        },
    ];
    RiskState::new(day("2026-11-30"), &allocations).unwrap()
}

fn equity_of(realised: &str, marked: Option<&str>) -> Equity {
    Equity {
        realised: a(realised),
        marked: marked.map(a),
    }
}

/// An opening book: the ledger side and the marks it was worth at the open.
fn opening(realised: &str, marked: &str) -> Equity {
    Equity {
        realised: a(realised),
        marked: Some(a(marked)),
    }
}

/// Opening sleeve equities, on the same comparable pair as their book.
fn opening_sleeves(cash: (&str, &str), options: (&str, &str)) -> BTreeMap<SleeveId, Equity> {
    BTreeMap::from([
        (SleeveId::CashIntraday, opening(cash.0, cash.1)),
        (SleeveId::Options, opening(options.0, options.1)),
    ])
}

fn sleeves(cash: &str, options: &str) -> BTreeMap<SleeveId, Equity> {
    BTreeMap::from([
        (SleeveId::CashIntraday, equity_of(cash, None)),
        (SleeveId::Options, equity_of(options, None)),
    ])
}

fn holdings(entries: &[(&str, &str)]) -> BTreeMap<String, Amount> {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_string(), a(value)))
        .collect()
}

fn quote(bid: &str, ask: &str, at: i64) -> Quote {
    Quote {
        bid: p(bid),
        ask: p(ask),
        bid_units: 1_000,
        deeper_bids: vec![],
        ask_units: 1_000,
        source: at,
        receipt: at,
    }
}

#[test]
fn a_policy_cannot_widen_the_executable_quote_limit() {
    fixture().validate().unwrap();
    assert_eq!(
        RiskPolicy {
            max_quote_age_ms: MAX_FINANCIAL_AGE_MS + 1,
            ..fixture()
        }
        .validate()
        .unwrap_err()
        .to_string(),
        "risk_quote_limit_widened"
    );
    assert_eq!(
        RiskPolicy {
            max_quote_age_ms: 0,
            ..fixture()
        }
        .validate()
        .unwrap_err()
        .to_string(),
        "risk_quote_limit_widened"
    );
    // A hand-built policy still cannot make a stale quote executable.
    assert_eq!(
        RiskPolicy {
            max_quote_age_ms: 9_000,
            ..fixture()
        }
        .quote_limit_ms(),
        MAX_FINANCIAL_AGE_MS
    );
    assert_eq!(fixture().quote_limit_ms(), 1_500);
    for broken in [
        RiskPolicy {
            daily_loss_bps: 0,
            ..fixture()
        },
        RiskPolicy {
            drawdown_bps: 10_001,
            ..fixture()
        },
        RiskPolicy {
            max_order_rupees: Amount::ZERO,
            ..fixture()
        },
        RiskPolicy {
            max_position_bps: 0,
            ..fixture()
        },
        RiskPolicy {
            max_group_bps: 10_001,
            ..fixture()
        },
        RiskPolicy {
            buys: RateLimit {
                actions: 0,
                window_ms: 60_000,
            },
            ..fixture()
        },
        RiskPolicy {
            revisions: RateLimit {
                actions: 1,
                window_ms: MAX_RATE_WINDOW_MS + 1,
            },
            ..fixture()
        },
        RiskPolicy {
            trail_bps: Some(10_000),
            ..fixture()
        },
        RiskPolicy {
            groups: BTreeMap::from([("".into(), BTreeSet::from(["NSE_EQ|AAA".into()]))]),
            ..fixture()
        },
        RiskPolicy {
            groups: BTreeMap::from([
                ("banking".into(), BTreeSet::from(["NSE_EQ|AAA".into()])),
                ("it".into(), BTreeSet::from(["NSE_EQ|AAA".into()])),
            ]),
            ..fixture()
        },
    ] {
        assert!(broken.validate().is_err(), "{broken:?}");
    }
}

#[test]
fn buys_hold_the_order_and_position_caps_exactly() {
    let state = state();
    let policy = fixture();
    let equity = equity_of("100000", Some("100000"));
    let held = holdings(&[("NSE_EQ|AAA", "35000")]);
    let book = BookView {
        equity,
        held: &held,
    };
    let buy = |units, price| RiskAction::Buy {
        sleeve: SleeveId::CashIntraday,
        key: "NSE_EQ|AAA",
        units,
        price: p(price),
    };
    // The position cap is 4000 bps of 100000, so 40000 in total.
    assert_eq!(
        state.admit(&policy, &buy(500, "10"), &book, AT).unwrap(),
        Ok(())
    );
    // Same cap through a fuller holding: 39000 plus 5000 leaves the cap.
    let full = holdings(&[("NSE_EQ|AAA", "39000")]);
    let wrapped = BookView {
        equity,
        held: &full,
    };
    assert_eq!(
        state.admit(&policy, &buy(500, "10"), &wrapped, AT).unwrap(),
        Err(RiskRefusal::PositionExposure)
    );
    // The order cap is absolute: 1000 units of 10.01 is 10010.
    assert_eq!(
        state
            .admit(&policy, &buy(1_000, "10.01"), &book, AT)
            .unwrap(),
        Err(RiskRefusal::OrderNotional)
    );
    let empty = holdings(&[]);
    let fresh = BookView {
        equity,
        held: &empty,
    };
    assert_eq!(
        state.admit(&policy, &buy(500, "10"), &fresh, AT).unwrap(),
        Ok(())
    );
    assert_eq!(
        state.admit(&policy, &buy(500, "10.01"), &book, AT).unwrap(),
        Err(RiskRefusal::OrderNotional)
    );
    // A book with no equity has no bps to measure against.
    let broke = BookView {
        equity: equity_of("0", Some("0")),
        held: &empty,
    };
    assert_eq!(
        state.admit(&policy, &buy(1, "10"), &broke, AT).unwrap(),
        Err(RiskRefusal::EquityUnavailable)
    );
}

#[test]
fn a_configured_group_caps_its_combined_value() {
    let state = state();
    let policy = RiskPolicy {
        max_order_rupees: a("20000"),
        ..fixture()
    };
    let equity = equity_of("100000", Some("100000"));
    let held = holdings(&[("NSE_EQ|AAA", "40000"), ("NSE_EQ|BBB", "10000")]);
    let book = BookView {
        equity,
        held: &held,
    };
    // The group cap is 6000 bps: 60000 across both banking keys.
    let buy = |units: u64| RiskAction::Buy {
        sleeve: SleeveId::CashIntraday,
        key: "NSE_EQ|BBB",
        units,
        price: p("10"),
    };
    assert_eq!(
        state.admit(&policy, &buy(1_000), &book, AT).unwrap(),
        Ok(())
    );
    assert_eq!(
        state.admit(&policy, &buy(1_001), &book, AT).unwrap(),
        Err(RiskRefusal::GroupExposure)
    );
    // An instrument outside every configured group is bounded by its own cap.
    let outside = RiskAction::Buy {
        sleeve: SleeveId::CashIntraday,
        key: "NSE_EQ|CCC",
        units: 500,
        price: p("10"),
    };
    assert!(policy.group_of("NSE_EQ|CCC").is_none());
    assert_eq!(state.admit(&policy, &outside, &book, AT).unwrap(), Ok(()));
}

#[test]
fn exits_and_tighter_stops_survive_the_latch() {
    let mut state = state();
    let policy = fixture();
    let book = BookView {
        equity: equity_of("97000", Some("97000")),
        held: &holdings(&[]),
    };
    let report = state
        .evaluate(&policy, false, book.equity, &sleeves("77000", "20000"), AT)
        .unwrap();
    assert_eq!(report.mode, RiskMode::Reducing);
    assert_eq!(
        state
            .admit(
                &policy,
                &RiskAction::Buy {
                    sleeve: SleeveId::CashIntraday,
                    key: "NSE_EQ|AAA",
                    units: 1,
                    price: p("10"),
                },
                &book,
                AT
            )
            .unwrap(),
        Err(RiskRefusal::Reducing)
    );
    assert_eq!(
        state
            .admit(
                &policy,
                &RiskAction::Raise {
                    sleeve: SleeveId::CashIntraday,
                    key: "NSE_EQ|AAA",
                    units: 0,
                    price: p("10"),
                },
                &book,
                AT
            )
            .unwrap(),
        Err(RiskRefusal::Reducing)
    );
    // A planned sell, a protective exit and a tighter stop are never refused.
    for action in [RiskAction::Exit, RiskAction::Tighten] {
        assert_eq!(state.admit(&policy, &action, &book, AT).unwrap(), Ok(()));
        state.record(&policy, &action, AT).unwrap();
    }
}

#[test]
fn rates_count_committed_actions_in_one_session_window() {
    let mut state = state();
    let policy = fixture();
    let book = BookView {
        equity: equity_of("100000", Some("100000")),
        held: &holdings(&[]),
    };
    let buy = RiskAction::Buy {
        sleeve: SleeveId::CashIntraday,
        key: "NSE_EQ|AAA",
        units: 100,
        price: p("10"),
    };
    // A wider stop places no order and still counts as one revision.
    let raise = RiskAction::Raise {
        sleeve: SleeveId::CashIntraday,
        key: "NSE_EQ|AAA",
        units: 0,
        price: p("10"),
    };
    // Previewing does not count: only a commit does.
    for _ in 0..5 {
        assert_eq!(state.admit(&policy, &buy, &book, AT).unwrap(), Ok(()));
    }
    assert!(state.buys.is_empty());
    for _ in 0..3 {
        state.record(&policy, &buy, AT).unwrap();
    }
    assert_eq!(
        state.admit(&policy, &buy, &book, AT).unwrap(),
        Err(RiskRefusal::BuyRate)
    );
    // The buy window expires; the revision counter is separate.
    let later = AT + policy.buys.window_ms + 1;
    assert_eq!(state.admit(&policy, &buy, &book, later).unwrap(), Ok(()));
    state.record(&policy, &raise, AT + 1_000).unwrap();
    state.record(&policy, &raise, AT + 2_000).unwrap();
    assert_eq!(
        state.admit(&policy, &raise, &book, AT + 3_000).unwrap(),
        Err(RiskRefusal::RevisionRate)
    );
    // A stamp from another session is not this session's rate.
    let mut rolled = state.clone();
    assert_eq!(
        rolled.record(&policy, &buy, NEXT).unwrap_err().to_string(),
        "risk_session_mismatch"
    );
    rolled
        .open_session(
            &policy,
            day("2026-12-01"),
            opening("100000", "100000"),
            &BTreeMap::new(),
        )
        .unwrap();
    assert!(rolled.buys.is_empty() && rolled.revisions.is_empty());
    assert_eq!(rolled.admit(&policy, &buy, &book, NEXT).unwrap(), Ok(()));
}

#[test]
fn a_daily_loss_latches_until_a_reviewed_reset() {
    let mut state = state();
    let policy = fixture();
    let book = |realised: &str| equity_of(realised, Some(realised));
    // 200 bps of 100000 is 2000: exactly at the limit is not a breach.
    let inside = state
        .evaluate(
            &policy,
            false,
            book("98000"),
            &sleeves("78000", "20000"),
            AT,
        )
        .unwrap();
    assert_eq!(inside.mode, RiskMode::Active);
    assert_eq!(inside.daily_loss, a("2000"));
    assert!(inside.latches.is_empty());
    let latched = state
        .evaluate(
            &policy,
            false,
            book("97999.99"),
            &sleeves("77999.99", "20000"),
            AT,
        )
        .unwrap();
    assert_eq!(latched.mode, RiskMode::Reducing);
    assert_eq!(latched.daily_loss, a("2000.01"));
    let latch = latched.latches[0];
    assert_eq!(latch.reason, RiskReason::DailyLoss);
    assert_eq!(latch.loss, a("2000.01"));
    assert_eq!(latch.limit, a("2000"));
    // Recovery does not clear the latch; only a reviewed reset does.
    let recovered = state
        .evaluate(
            &policy,
            false,
            book("101000"),
            &sleeves("81000", "20000"),
            AT,
        )
        .unwrap();
    assert_eq!(recovered.mode, RiskMode::Reducing);
    assert_eq!(recovered.daily_loss, Amount::ZERO);
    // The latch is durable: it survives a restart and keeps the mode.
    let reloaded: RiskState =
        serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
    assert_eq!(reloaded, state);
    assert_eq!(RiskMode::of(false, &reloaded.latches), RiskMode::Reducing);
    // A halted book reports the halt authority's answer.
    assert_eq!(RiskMode::of(true, &reloaded.latches), RiskMode::Halted);
    state
        .review_reset(
            opening("101000", "101000"),
            &opening_sleeves(("81000", "81000"), ("20000", "20000")),
        )
        .unwrap();
    assert!(state.latches.is_empty());
    assert_eq!(state.baseline.realised, a("101000"));
    let reviewed = state
        .evaluate(
            &policy,
            false,
            book("101000"),
            &sleeves("81000", "20000"),
            AT,
        )
        .unwrap();
    assert_eq!(reviewed.mode, RiskMode::Active);
}

#[test]
fn degraded_marks_freeze_the_high_water_and_drawdown() {
    let mut state = state();
    let policy = RiskPolicy {
        daily_loss_bps: 10_000,
        sleeves: limits(10_000),
        ..fixture()
    };
    let loose = sleeves("70000", "20000");
    // Without a fresh mark for every holding, no marked loss can trip and the
    // high-water mark stays where it was.
    let degraded = state
        .evaluate(&policy, false, equity_of("90000", None), &loose, AT)
        .unwrap();
    assert_eq!(degraded.coverage, Coverage::Degraded);
    assert_eq!(degraded.drawdown, Amount::ZERO);
    assert_eq!(degraded.high_water, a("100000"));
    assert_eq!(degraded.mode, RiskMode::Active);
    let complete = state
        .evaluate(
            &policy,
            false,
            equity_of("110000", Some("110000")),
            &sleeves("90000", "20000"),
            AT,
        )
        .unwrap();
    assert_eq!(complete.coverage, Coverage::Complete);
    assert_eq!(complete.high_water, a("110000"));
}

#[test]
fn a_marked_drawdown_latches_and_survives_the_session() {
    let mut state = state();
    let policy = fixture();
    state
        .evaluate(
            &policy,
            false,
            equity_of("120000", Some("120000")),
            &sleeves("100000", "20000"),
            AT,
        )
        .unwrap();
    // The book keeps its gains, so no daily loss, but 6000 falls off the
    // 120000 high-water mark, past the 500 bps limit of 6000.
    // Exactly at the 500 bps limit of 6000 is not a breach.
    let at_limit = state
        .evaluate(
            &policy,
            false,
            equity_of("114000", Some("114000")),
            &sleeves("94000", "20000"),
            AT,
        )
        .unwrap();
    assert_eq!(at_limit.drawdown, a("6000"));
    assert!(at_limit.latches.is_empty());
    let report = state
        .evaluate(
            &policy,
            false,
            equity_of("113999", Some("113999")),
            &sleeves("93999", "20000"),
            AT,
        )
        .unwrap();
    assert_eq!(report.drawdown, a("6001"));
    assert_eq!(report.latches[0].reason, RiskReason::Drawdown);
    assert_eq!(report.mode, RiskMode::Reducing);
    // A new session keeps a drawdown latch unless the policy says otherwise.
    state
        .open_session(
            &policy,
            day("2026-12-01"),
            opening("114000", "114000"),
            &opening_sleeves(("94000", "94000"), ("20000", "20000")),
        )
        .unwrap();
    assert!(!state.latches.is_empty());
    // The marked high-water mark carries: the close is below it.
    assert_eq!(state.high_water, a("120000"));
    let mut resetting = policy.clone();
    resetting.reset_drawdown_on_open = true;
    state
        .open_session(
            &resetting,
            day("2026-12-01"),
            opening("114000", "114000"),
            &opening_sleeves(("94000", "94000"), ("20000", "20000")),
        )
        .unwrap();
    assert!(state.latches.is_empty());
    assert_eq!(state.high_water, a("114000"));
}

#[test]
fn one_sleeve_loss_is_constrained() {
    let mut state = state();
    let policy = fixture();
    // The options sleeve loses 800 of its 20000, exactly 400 bps.
    let inside = state
        .evaluate(
            &policy,
            false,
            equity_of("99200", Some("99200")),
            &sleeves("80000", "19200"),
            AT,
        )
        .unwrap();
    assert_eq!(inside.mode, RiskMode::Active);
    let breached = state
        .evaluate(
            &policy,
            false,
            equity_of("99199", Some("99199")),
            &sleeves("80000", "19199"),
            AT,
        )
        .unwrap();
    assert_eq!(breached.mode, RiskMode::Reducing);
    let latch = breached.latches[0];
    assert_eq!(
        (latch.scope, latch.reason),
        (RiskScope::Sleeve(SleeveId::Options), RiskReason::DailyLoss)
    );
    assert_eq!(latch.limit, a("800"));
    // The latch is the options sleeve's alone: its buys wait, cash intraday
    // still buys, and an exit is never refused.
    let held = holdings(&[]);
    let book = BookView {
        equity: equity_of("99199", Some("99199")),
        held: &held,
    };
    let buy = |sleeve| RiskAction::Buy {
        sleeve,
        key: "NSE_EQ|AAA",
        units: 1,
        price: p("10"),
    };
    let admitted = |action: &RiskAction<'_>| state.admit(&policy, action, &book, AT).unwrap();
    assert_eq!(
        admitted(&buy(SleeveId::Options)),
        Err(RiskRefusal::SleeveReducing)
    );
    assert_eq!(admitted(&buy(SleeveId::CashIntraday)), Ok(()));
    assert_eq!(admitted(&RiskAction::Exit), Ok(()));
    // The swing sleeve has no session loss limit, so no loss latches it.
    let mut swing = state.clone();
    swing
        .sleeve_baselines
        .insert(SleeveId::CashSwing, opening("10000", "10000"));
    let mut lossy = sleeves("80000", "19199");
    lossy.insert(SleeveId::CashSwing, equity_of("1", Some("1")));
    let report = swing
        .evaluate(
            &policy,
            false,
            equity_of("99199", Some("99199")),
            &lossy,
            AT,
        )
        .unwrap();
    assert!(
        !report
            .latches
            .iter()
            .any(|latch| latch.scope == RiskScope::Sleeve(SleeveId::CashSwing))
    );
}

#[test]
fn a_capital_transfer_moves_the_baselines_with_it() {
    let mut state = state();
    let policy = fixture();
    state.transfer(SleeveId::CashIntraday, a("10000")).unwrap();
    assert_eq!(state.baseline.realised, a("110000"));
    assert_eq!(state.baseline.marked, Some(a("110000")));
    assert_eq!(state.high_water, a("110000"));
    assert_eq!(
        state.sleeve_baselines[&SleeveId::CashIntraday].realised,
        a("90000")
    );
    let report = state
        .evaluate(
            &policy,
            false,
            equity_of("110000", Some("110000")),
            &sleeves("90000", "20000"),
            AT,
        )
        .unwrap();
    assert_eq!(report.daily_loss, Amount::ZERO);
    assert_eq!(report.drawdown, Amount::ZERO);
    state.transfer(SleeveId::CashIntraday, a("-5000")).unwrap();
    assert_eq!(state.baseline.realised, a("105000"));
    assert_eq!(
        state
            .sleeve_baselines
            .values()
            .try_fold(Amount::ZERO, |sum, equity| Ok::<
                _,
                Box<dyn std::error::Error>,
            >(
                sum.checked_add(equity.realised)?
            ))
            .unwrap(),
        state.baseline.realised
    );
    // A withdrawal past the sleeve's capital is refused and changes nothing.
    assert_eq!(
        state
            .transfer(SleeveId::CashIntraday, a("-1000000"))
            .unwrap_err()
            .to_string(),
        "risk_baseline_negative"
    );
    assert_eq!(state.baseline.realised, a("105000"));
    assert_eq!(
        state.sleeve_baselines[&SleeveId::CashIntraday].realised,
        a("85000")
    );
}

#[test]
fn a_trailing_stop_ratchets_only_up_from_fresh_bids() {
    let policy = fixture();
    let tick = p("0.05");
    let fresh = quote("100", "100.05", AT);
    // 300 bps below 100 is 97, already on the tick.
    assert_eq!(
        trailed_stop(&policy, None, Some(&fresh), AT, tick).unwrap(),
        Some(p("97"))
    );
    let higher = quote("110", "110.05", AT);
    assert_eq!(
        trailed_stop(&policy, Some(p("97")), Some(&higher), AT, tick).unwrap(),
        Some(p("106.70"))
    );
    // A falling bid never loosens the recorded stop.
    let lower = quote("105", "105.05", AT);
    assert_eq!(
        trailed_stop(&policy, Some(p("106.70")), Some(&lower), AT, tick).unwrap(),
        None
    );
    // Off-tick trails floor to the instrument's tick.
    let off_tick = quote("100.03", "100.08", AT);
    assert_eq!(
        trailed_stop(&policy, None, Some(&off_tick), AT, tick).unwrap(),
        Some(p("97"))
    );
    // Freshness is exactly the policy's limit, and never wider.
    let edge = quote("100", "100.05", AT - policy.max_quote_age_ms);
    assert!(
        trailed_stop(&policy, None, Some(&edge), AT, tick)
            .unwrap()
            .is_some()
    );
    let stale = quote("100", "100.05", AT - policy.max_quote_age_ms - 1);
    assert_eq!(
        trailed_stop(&policy, None, Some(&stale), AT, tick).unwrap(),
        None
    );
    let capped = RiskPolicy {
        max_quote_age_ms: MAX_FINANCIAL_AGE_MS,
        ..fixture()
    };
    let cap_edge = quote("100", "100.05", AT - MAX_FINANCIAL_AGE_MS);
    assert!(
        trailed_stop(&capped, None, Some(&cap_edge), AT, tick)
            .unwrap()
            .is_some()
    );
    let cap_stale = quote("100", "100.05", AT - MAX_FINANCIAL_AGE_MS - 1);
    assert_eq!(
        trailed_stop(&capped, None, Some(&cap_stale), AT, tick).unwrap(),
        None
    );
    // A crossed quote, a missing bid and a disabled trail leave the stop alone.
    let crossed = quote("100.10", "100.05", AT);
    assert_eq!(
        trailed_stop(&policy, None, Some(&crossed), AT, tick).unwrap(),
        None
    );
    assert_eq!(trailed_stop(&policy, None, None, AT, tick).unwrap(), None);
    assert_eq!(
        trailed_stop(
            &RiskPolicy {
                trail_bps: None,
                ..fixture()
            },
            None,
            Some(&fresh),
            AT,
            tick
        )
        .unwrap(),
        None
    );
}

#[test]
fn a_marked_carry_never_reads_as_a_loss_when_marks_go_stale() {
    let mut state = state();
    let policy = RiskPolicy {
        daily_loss_bps: 500,
        sleeves: limits(500),
        ..fixture()
    };
    // The session opens on a profitable carry: the marks are worth 100000
    // while the ledger alone, what a stale book falls back to, shows 90000.
    state
        .open_session(
            &policy,
            day("2026-11-30"),
            opening("90000", "100000"),
            &opening_sleeves(("80000", "90000"), ("10000", "10000")),
        )
        .unwrap();
    // Coverage degrades and the ledger is exactly its own baseline, so the
    // disappeared marks are not a loss.
    let stale = state
        .evaluate(
            &policy,
            false,
            equity_of("90000", None),
            &sleeves("80000", "10000"),
            AT,
        )
        .unwrap();
    assert_eq!(stale.coverage, Coverage::Degraded);
    assert_eq!(stale.daily_loss, Amount::ZERO);
    assert_eq!(stale.mode, RiskMode::Active);
    assert!(stale.latches.is_empty());
    // The marked side still compares with the marked opening, so a real
    // marked loss with fresh marks still latches.
    let marked = state
        .evaluate(
            &policy,
            false,
            equity_of("90000", Some("100000")),
            &sleeves("80000", "10000"),
            AT,
        )
        .unwrap();
    assert_eq!(marked.coverage, Coverage::Complete);
    assert_eq!(marked.daily_loss, Amount::ZERO);
    // A genuine ledger loss is measured against the ledger baseline.
    let losing = state
        .evaluate(
            &policy,
            false,
            equity_of("85000", None),
            &sleeves("75000", "10000"),
            AT,
        )
        .unwrap();
    assert_eq!(losing.daily_loss, a("5000"));
    assert_eq!(losing.latches[0].reason, RiskReason::DailyLoss);
}

#[test]
fn a_session_roll_carries_the_high_water_before_any_latch() {
    let mut state = state();
    let policy = fixture();
    // A marked gain raises the high-water mark to 120000 with no latch.
    let peak = state
        .evaluate(
            &policy,
            false,
            equity_of("120000", Some("120000")),
            &sleeves("100000", "20000"),
            AT,
        )
        .unwrap();
    assert_eq!(peak.high_water, a("120000"));
    assert!(peak.latches.is_empty());
    // The session rolls at a lower close, still without a latch.
    state
        .open_session(
            &policy,
            day("2026-12-01"),
            opening("113000", "113000"),
            &opening_sleeves(("93000", "93000"), ("20000", "20000")),
        )
        .unwrap();
    assert_eq!(state.high_water, a("120000"));
    assert_eq!(state.baseline.realised, a("113000"));
    // The new session measures its drawdown from the carried mark: 7000 falls
    // off 120000, past the 500 bps limit of 6000.
    let report = state
        .evaluate(
            &policy,
            false,
            equity_of("113000", Some("113000")),
            &sleeves("93000", "20000"),
            NEXT,
        )
        .unwrap();
    assert_eq!(report.drawdown, a("7000"));
    assert_eq!(report.latches[0].reason, RiskReason::Drawdown);
    // An explicit reset puts the mark at the close and clears that latch.
    let mut resetting = fixture();
    resetting.reset_drawdown_on_open = true;
    state
        .open_session(
            &resetting,
            day("2026-12-02"),
            opening("113000", "113000"),
            &opening_sleeves(("93000", "93000"), ("20000", "20000")),
        )
        .unwrap();
    assert_eq!(state.high_water, a("113000"));
    assert!(state.latches.is_empty());
}

#[test]
fn only_a_risk_increasing_revision_counts() {
    let base = ExitIntent {
        target: Some(p("120")),
        stop: Some(p("95")),
        time: Some(AT),
    };
    let changed = |target: Option<&str>, stop: Option<&str>, time: Option<i64>| ExitIntent {
        target: target.map(p),
        stop: stop.map(p),
        time,
    };
    assert_eq!(revision(&base, &base), Revision::Unchanged);
    // A lower stop or a later exit raises risk.
    assert_eq!(
        revision(&base, &changed(Some("120"), Some("90"), Some(AT))),
        Revision::Raise
    );
    assert_eq!(
        revision(&base, &changed(Some("120"), Some("95"), Some(AT + 60_000))),
        Revision::Raise
    );
    // A higher target never delays a protective exit, so it is not an action.
    assert_eq!(
        revision(&base, &changed(Some("130"), Some("95"), Some(AT))),
        Revision::Unchanged
    );
    // A higher stop or an earlier exit lowers risk and is never throttled.
    assert_eq!(
        revision(&base, &changed(Some("120"), Some("99"), Some(AT))),
        Revision::Tighten
    );
    assert_eq!(
        revision(&base, &changed(Some("120"), Some("95"), Some(AT - 60_000))),
        Revision::Tighten
    );
}

#[test]
fn a_zero_unit_revision_holds_only_the_latch_and_the_rate() {
    let mut state = state();
    let policy = RiskPolicy {
        max_position_bps: 1_000,
        ..fixture()
    };
    // The holding is far above its 1000 bps cap of 100000.
    let held = holdings(&[("NSE_EQ|AAA", "50000")]);
    let book = BookView {
        equity: equity_of("100000", Some("100000")),
        held: &held,
    };
    let raise = RiskAction::Raise {
        sleeve: SleeveId::CashIntraday,
        key: "NSE_EQ|AAA",
        units: 0,
        price: p("50"),
    };
    // A wider stop places no order, so the position cap cannot bound it.
    assert_eq!(state.admit(&policy, &raise, &book, AT).unwrap(), Ok(()));
    // The revision window still bounds it.
    state.record(&policy, &raise, AT).unwrap();
    state.record(&policy, &raise, AT + 1_000).unwrap();
    assert_eq!(
        state.admit(&policy, &raise, &book, AT + 2_000).unwrap(),
        Err(RiskRefusal::RevisionRate)
    );
    // The same holding cannot take a buy: the position cap bounds an order.
    let buy = RiskAction::Buy {
        sleeve: SleeveId::CashIntraday,
        key: "NSE_EQ|AAA",
        units: 100,
        price: p("10"),
    };
    assert_eq!(
        state.admit(&policy, &buy, &book, AT).unwrap(),
        Err(RiskRefusal::PositionExposure)
    );
}
