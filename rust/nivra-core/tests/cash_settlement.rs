//! Same-session and delivered cash sales: the statutory STT split and the
//! settlement of a delivered sale's proceeds.

use nivra_core::book::{Product, SleeveId};
use nivra_core::execution::{ExitIntent, ExitReason, Instrument, Portfolio, Quote, Refusal};
use nivra_core::finance::{Amount, CostStack, Price};

/// 2026-11-19 11:00 IST, inside the cash session.
const AT: i64 = 1_795_066_200_000;
const DAY_MS: i64 = 86_400_000;

fn a(text: &str) -> Amount {
    Amount::parse(text).unwrap()
}

fn price(text: &str) -> Price {
    Price::parse(text).unwrap()
}

fn shipped() -> CostStack {
    serde_json::from_str(include_str!("../../../fixtures/paper-costs.json")).unwrap()
}

fn cash_book() -> Portfolio {
    let mut book = Portfolio::with_capital(a("10000"));
    book.costs = Some(shipped());
    book
}

/// A book whose capital is the cash swing sleeve: CNC lots held across
/// sessions, sold as delivery.
fn swing_book() -> Portfolio {
    let mut book = Portfolio::with_allocations(vec![nivra_core::sleeve::Allocation {
        at_ms: 0,
        sleeve: SleeveId::CashSwing,
        amount: a("10000"),
        reason: "initial".into(),
    }]);
    book.costs = Some(shipped());
    book
}

fn instrument(etf: bool) -> Instrument {
    Instrument {
        key: "NSE_EQ|INE000000001".into(),
        symbol: "FIXTURE".into(),
        series: "EQ".into(),
        tick: price("0.05"),
        etf,
    }
}

fn quote(at: i64, bid: &str, ask: &str, units: u64) -> Quote {
    Quote {
        bid: price(bid),
        ask: price(ask),
        bid_units: units,
        deeper_bids: Vec::new(),
        ask_units: units,
        source: at,
        receipt: at,
    }
}

fn exit() -> ExitIntent {
    ExitIntent {
        target: Some(price("130")),
        stop: Some(price("90")),
        time: None,
    }
}

#[test]
fn a_same_session_round_trip_pays_intraday_stt_and_settles_at_once() {
    let (i, mut book) = (instrument(false), cash_book());
    book.execute_plan(
        AT,
        &i,
        &quote(AT, "99.95", "100", 100),
        nivra_core::execution::PlanOrder {
            sleeve: nivra_core::book::SleeveId::CashIntraday,
            buy: true,
            units: 10,
            max_price: price("100.05"),
            exit: exit(),
            decision: "entry",
        },
    )
    .unwrap()
    .unwrap();
    // A 1,000-rupee MIS purchase pays no STT (the NSE intraday buy rate is
    // zero): stamp 0.03, exchange 0.0307, SEBI 0.001, brokerage 0.01 and GST
    // 0.007506 on those. A delivery purchase would add one rupee of STT.
    assert_eq!(book.fills[0].product, nivra_core::book::Product::Mis);
    assert_eq!(book.fills[0].intraday_units, 10);
    assert_eq!(book.fills[0].fee, a("0.08"));

    book.execute_plan(
        AT + 60_000,
        &i,
        &quote(AT + 60_000, "100", "100.05", 100),
        nivra_core::execution::PlanOrder {
            sleeve: nivra_core::book::SleeveId::CashIntraday,
            buy: false,
            units: 10,
            max_price: price("99.95"),
            exit: ExitIntent::default(),
            decision: "target",
        },
    )
    .unwrap()
    .unwrap();
    let sale = book.fills.last().unwrap();
    // The units were bought in this session, so the sale is intraday: its STT
    // is 0.025% (0.25, rounded to zero rupees) and no depository charge applies.
    assert_eq!(sale.intraday_units, 10);
    assert_eq!(sale.fee, a("0.05"), "intraday STT, no deposit charge");
    // Intraday proceeds are spendable in the same session.
    assert_eq!(
        book.sleeve_spendable_cash(SleeveId::CashIntraday, AT + 60_000)
            .unwrap(),
        book.sleeve_cash(SleeveId::CashIntraday).unwrap()
    );
    book.reconcile().unwrap();

    // The MIS session: entries stop at 15:05, open lots square off at 15:15
    // on a fresh bid, and a lot with no bid by the close is carried as CNC
    // and unwinds at the next session's first fresh bid.
    let minute = |hhmm: i64| AT + (hhmm / 100 * 60 + hhmm % 100 - 11 * 60) * 60_000;
    let other = Instrument {
        key: "NSE_EQ|INE000000002".into(),
        ..instrument(false)
    };
    let mis_buy = |book: &mut Portfolio, i: &Instrument, at: i64| {
        book.execute_plan(
            at,
            i,
            &quote(at, "99.95", "100", 100),
            nivra_core::execution::PlanOrder {
                sleeve: SleeveId::CashIntraday,
                buy: true,
                units: 10,
                max_price: price("100.05"),
                exit: exit(),
                decision: "entry",
            },
        )
        .unwrap()
        .map_err(|refused| refused.reason)
    };
    mis_buy(&mut book, &i, minute(1500)).unwrap();
    mis_buy(&mut book, &other, minute(1500)).unwrap();
    let late = mis_buy(&mut book, &i, minute(1505)).unwrap_err();
    assert_eq!(late, Refusal::MisEntryCutoffReached);
    assert_eq!(late.code(), "mis_entry_cutoff_reached");
    // 15:14: no plan exit fires, so both lots stay open.
    let held = |at: i64| {
        std::collections::BTreeMap::from([(i.key.clone(), quote(at, "100", "100.05", 100))])
    };
    book.protect(minute(1514), &held(minute(1514))).unwrap();
    assert_eq!(book.positions.len(), 2);
    // 15:15: the lot with a fresh bid squares off as intraday turnover; the
    // other has no quote, so it waits with its square-off pending.
    book.protect(minute(1515), &held(minute(1515))).unwrap();
    let squared = book.fills.last().unwrap();
    assert_eq!(
        (squared.exit_reason, squared.intraday_units, squared.product),
        (Some(ExitReason::MisSquareOff), 10, Product::Mis)
    );
    assert!(
        squared.fee < a("1"),
        "intraday STT and no depository charge"
    );
    assert!(!book.positions.contains_key(&i.key));
    assert_eq!(
        book.positions[&other.key].exit_trigger,
        Some(ExitReason::MisSquareOff)
    );
    // The close carries the unpriced lot as CNC: no fill, no cash moved.
    let cash = book.cash;
    let fills = book.fills.len();
    assert!(nivra_core::decision::close_portfolio(&mut book, minute(1530)).unwrap());
    assert_eq!((book.cash, book.fills.len()), (cash, fills));
    assert_eq!(book.conversions.len(), 1);
    let carried = &book.positions[&other.key];
    assert_eq!(
        (carried.product, carried.exit_trigger),
        (Product::Cnc, Some(ExitReason::ConversionUnwind))
    );
    // The carried book reloads and reconciles, then unwinds at the next open
    // as a delivered sale: delivery STT and the depository charge.
    let mut next: Portfolio = serde_json::from_value(serde_json::to_value(&book).unwrap()).unwrap();
    next.costs = Some(shipped());
    next.reconcile().unwrap();
    next.closed = false;
    let open = minute(1500) + DAY_MS - (5 * 60 + 44) * 60_000;
    next.protect(
        open,
        &std::collections::BTreeMap::from([(other.key.clone(), quote(open, "101", "101.05", 100))]),
    )
    .unwrap();
    let unwound = next.fills.last().unwrap();
    assert_eq!(
        (unwound.exit_reason, unwound.intraday_units, unwound.product),
        (Some(ExitReason::ConversionUnwind), 0, Product::Cnc)
    );
    assert!(unwound.fee > a("15.93"), "delivery sale pays the DP charge");
    assert!(next.positions.is_empty());
    next.reconcile().unwrap();
}

#[test]
fn a_delivered_sale_pays_delivery_stt_and_settles_in_a_later_session() {
    let (i, mut book) = (instrument(false), swing_book());
    book.execute_plan(
        AT,
        &i,
        &quote(AT, "99.95", "100", 100),
        nivra_core::execution::PlanOrder {
            sleeve: nivra_core::book::SleeveId::CashSwing,
            buy: true,
            units: 10,
            max_price: price("100.05"),
            exit: exit(),
            decision: "entry",
        },
    )
    .unwrap()
    .unwrap();
    let (sale_at, sale_quote) = (AT + DAY_MS, quote(AT + DAY_MS, "110", "110.05", 200));
    book.execute_plan(
        sale_at,
        &i,
        &sale_quote,
        nivra_core::execution::PlanOrder {
            sleeve: nivra_core::book::SleeveId::CashSwing,
            buy: false,
            units: 10,
            max_price: price("109.90"),
            exit: ExitIntent::default(),
            decision: "target",
        },
    )
    .unwrap()
    .unwrap();
    let sale = book.fills.last().unwrap();
    // Units held from an earlier session are a delivered sale: 0.1% STT
    // (1.10, one rupee) and the 15.93 depository charge on the sale.
    assert_eq!(sale.intraday_units, 0);
    assert_eq!(sale.fee, a("16.99"));

    // The book's ledger holds the proceeds; cash_swing credits 80% of CNC
    // delivery sale proceeds as same-day BuyOnly cash and holds 20% until D+1.
    // The buy fills at the ask plus 5 bps, rounded up to the tick: 100.05.
    let spent_by_buy = a("1001.58");
    let net_proceeds = a("1082.01");
    let same_day_credit = a("865.60");
    let spendable_today = a("8998.42").checked_add(same_day_credit).unwrap();
    assert_eq!(
        book.sleeve_cash(SleeveId::CashSwing).unwrap(),
        a("10000")
            .checked_sub(spent_by_buy)
            .unwrap()
            .checked_add(net_proceeds)
            .unwrap()
    );
    assert_eq!(
        book.sleeve_spendable_cash(SleeveId::CashSwing, sale_at)
            .unwrap(),
        spendable_today
    );
    assert_eq!(
        book.sleeve_unsettled_cash(SleeveId::CashSwing, sale_at)
            .unwrap(),
        net_proceeds.checked_sub(same_day_credit).unwrap()
    );

    // 90 units at 110.05 costs 9,904.50 plus its fee: more than today's
    // settled + 80% BuyOnly cash (9,864.02), and less than full cash once
    // the remaining 20% settles on D+1 (10,080.43).
    let units = 90;
    let refusal = book
        .execute_plan(
            sale_at + 60_000,
            &i,
            &quote(sale_at + 60_000, "109.95", "110", 200),
            nivra_core::execution::PlanOrder {
                sleeve: nivra_core::book::SleeveId::CashSwing,
                buy: true,
                units,
                max_price: price("110.10"),
                exit: exit(),
                decision: "entry-2",
            },
        )
        .unwrap()
        .unwrap_err();
    assert_eq!(refusal.code(), Refusal::InsufficientCash.code());
    assert_eq!(refusal.facts.cash.as_deref(), Some("9864.02"));

    // The next session spends it.
    let next = sale_at + DAY_MS;
    assert_eq!(
        book.sleeve_spendable_cash(SleeveId::CashSwing, next)
            .unwrap(),
        book.sleeve_cash(SleeveId::CashSwing).unwrap()
    );
    book.execute_plan(
        next,
        &i,
        &quote(next, "109.95", "110", 200),
        nivra_core::execution::PlanOrder {
            sleeve: nivra_core::book::SleeveId::CashSwing,
            buy: true,
            units,
            max_price: price("110.10"),
            exit: exit(),
            decision: "entry-2",
        },
    )
    .unwrap()
    .unwrap();
    book.reconcile().unwrap();
}

#[test]
fn an_etf_pays_no_stt_on_the_buy_side() {
    let (i, mut book) = (instrument(true), cash_book());
    book.execute_plan(
        AT,
        &i,
        &quote(AT, "99.95", "100", 100),
        nivra_core::execution::PlanOrder {
            sleeve: nivra_core::book::SleeveId::CashIntraday,
            buy: true,
            units: 10,
            max_price: price("100.05"),
            exit: exit(),
            decision: "entry",
        },
    )
    .unwrap()
    .unwrap();
    // No STT: stamp duty 0.03, exchange 0.0307, SEBI 0.001, brokerage 0.01 and
    // 0.007506 of GST on those.
    assert_eq!(book.fills[0].fee, a("0.08"));
    assert_eq!(i.cost_class(), nivra_core::finance::CostClass::Etf);
}

#[test]
fn a_fill_cannot_claim_more_intraday_units_than_it_sold() {
    let (i, mut book) = (instrument(false), cash_book());
    book.execute_plan(
        AT,
        &i,
        &quote(AT, "99.95", "100", 100),
        nivra_core::execution::PlanOrder {
            sleeve: nivra_core::book::SleeveId::CashIntraday,
            buy: true,
            units: 10,
            max_price: price("100.05"),
            exit: exit(),
            decision: "entry",
        },
    )
    .unwrap()
    .unwrap();
    book.fills[0].intraday_units = 1;
    assert_eq!(
        book.reconcile().unwrap_err().to_string(),
        "fill_intraday_units"
    );
}
