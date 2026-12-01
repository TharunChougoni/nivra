//! Unit tests with explicit fixture policy. Deployment numbers are chosen
//! later, against the configured sleeves and real lot sizes.

use super::*;
use crate::execution::Quote;
use crate::finance::{Amount, Price};
use crate::sleeve::Allocation;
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
        sleeve_loss_bps: 400,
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
    }
}

fn state() -> RiskState {
    let allocations = [
        Allocation {
            at_ms: AT,
            sleeve: Sleeve::Cash,
            amount: a("80000"),
            reason: "config_sleeves".into(),
        },
        Allocation {
            at_ms: AT,
            sleeve: Sleeve::Options,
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

fn sleeves(cash: &str, options: &str) -> BTreeMap<Sleeve, Equity> {
    BTreeMap::from([
        (Sleeve::Cash, equity_of(cash, None)),
        (Sleeve::Options, equity_of(options, None)),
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
            sleeve_loss_bps: 0,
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
        key: "NSE_EQ|AAA",
        units: 100,
        price: p("10"),
    };
    // A wider stop places no order and still counts as one revision.
    let raise = RiskAction::Raise {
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
        .open_session(&policy, day("2026-12-01"), a("100000"), &BTreeMap::new())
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
    assert_eq!(inside.mode, RiskMode::Normal);
    assert_eq!(inside.daily_loss, a("2000"));
    assert!(inside.latch.is_none());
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
    let latch = latched.latch.unwrap();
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
    assert_eq!(
        RiskMode::of(false, reloaded.latch.as_ref()),
        RiskMode::Reducing
    );
    // A halted book reports the halt authority's answer.
    assert_eq!(
        RiskMode::of(true, reloaded.latch.as_ref()),
        RiskMode::Halted
    );
    state
        .review_reset(book("101000"), &sleeves("81000", "20000"))
        .unwrap();
    assert!(state.latch.is_none());
    assert_eq!(state.baseline, a("101000"));
    let reviewed = state
        .evaluate(
            &policy,
            false,
            book("101000"),
            &sleeves("81000", "20000"),
            AT,
        )
        .unwrap();
    assert_eq!(reviewed.mode, RiskMode::Normal);
}

#[test]
fn degraded_marks_freeze_the_high_water_and_drawdown() {
    let mut state = state();
    let policy = RiskPolicy {
        daily_loss_bps: 10_000,
        sleeve_loss_bps: 10_000,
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
    assert_eq!(degraded.mode, RiskMode::Normal);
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
    assert!(at_limit.latch.is_none());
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
    assert_eq!(report.latch.unwrap().reason, RiskReason::Drawdown);
    assert_eq!(report.mode, RiskMode::Reducing);
    // A new session keeps a drawdown latch unless the policy says otherwise.
    state
        .open_session(
            &policy,
            day("2026-12-01"),
            a("114000"),
            &BTreeMap::from([(Sleeve::Cash, a("94000")), (Sleeve::Options, a("20000"))]),
        )
        .unwrap();
    assert!(state.latch.is_some());
    let mut resetting = policy.clone();
    resetting.reset_drawdown_on_open = true;
    state
        .open_session(
            &resetting,
            day("2026-12-01"),
            a("114000"),
            &BTreeMap::from([(Sleeve::Cash, a("94000")), (Sleeve::Options, a("20000"))]),
        )
        .unwrap();
    assert!(state.latch.is_none());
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
    assert_eq!(inside.mode, RiskMode::Normal);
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
    let latch = breached.latch.unwrap();
    assert_eq!(latch.reason, RiskReason::SleeveLoss(Sleeve::Options));
    assert_eq!(latch.limit, a("800"));
}

#[test]
fn a_capital_transfer_moves_the_baselines_with_it() {
    let mut state = state();
    let policy = fixture();
    state.transfer(Sleeve::Cash, a("10000")).unwrap();
    assert_eq!(state.baseline, a("110000"));
    assert_eq!(state.high_water, a("110000"));
    assert_eq!(state.sleeve_baselines[&Sleeve::Cash], a("90000"));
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
    state.transfer(Sleeve::Cash, a("-5000")).unwrap();
    assert_eq!(state.baseline, a("105000"));
    assert_eq!(
        state
            .sleeve_baselines
            .values()
            .try_fold(Amount::ZERO, |sum, amount| Ok::<
                _,
                Box<dyn std::error::Error>,
            >(
                sum.checked_add(*amount)?
            ))
            .unwrap(),
        state.baseline
    );
    // A withdrawal past the sleeve's capital is refused and changes nothing.
    assert_eq!(
        state
            .transfer(Sleeve::Cash, a("-1000000"))
            .unwrap_err()
            .to_string(),
        "risk_baseline_negative"
    );
    assert_eq!(state.baseline, a("105000"));
    assert_eq!(state.sleeve_baselines[&Sleeve::Cash], a("85000"));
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
