//! Same-session and delivered cash sales: the statutory STT split and the
//! settlement of a delivered sale's proceeds.

use nivra_core::execution::{ExitIntent, Instrument, Portfolio, Quote, Refusal};
use nivra_core::finance::{Amount, CostStack, Price};
use nivra_core::sleeve::Sleeve;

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
        true,
        10,
        price("100.05"),
        exit(),
        "entry",
    )
    .unwrap()
    .unwrap();
    // A 1,000-rupee delivery purchase: STT 1.00 (0.1%, one rupee), stamp 0.03,
    // exchange 0.0307, SEBI 0.001, brokerage 0.01 and GST 0.007506 on those.
    assert_eq!(book.fills[0].fee, a("1.08"));

    book.execute_plan(
        AT + 60_000,
        &i,
        &quote(AT + 60_000, "100", "100.05", 100),
        false,
        10,
        price("99.95"),
        ExitIntent::default(),
        "target",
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
        book.sleeve_spendable_cash(Sleeve::Cash, AT + 60_000)
            .unwrap(),
        book.sleeve_cash(Sleeve::Cash).unwrap()
    );
    book.reconcile().unwrap();
}

#[test]
fn a_delivered_sale_pays_delivery_stt_and_settles_in_a_later_session() {
    let (i, mut book) = (instrument(false), cash_book());
    book.execute_plan(
        AT,
        &i,
        &quote(AT, "99.95", "100", 100),
        true,
        10,
        price("100.05"),
        exit(),
        "entry",
    )
    .unwrap()
    .unwrap();
    let (sale_at, sale_quote) = (AT + DAY_MS, quote(AT + DAY_MS, "110", "110.05", 200));
    book.execute_plan(
        sale_at,
        &i,
        &sale_quote,
        false,
        10,
        price("109.90"),
        ExitIntent::default(),
        "target",
    )
    .unwrap()
    .unwrap();
    let sale = book.fills.last().unwrap();
    // Units held from an earlier session are a delivered sale: 0.1% STT
    // (1.10, one rupee) and the 15.93 depository charge on the sale.
    assert_eq!(sale.intraday_units, 0);
    assert_eq!(sale.fee, a("16.99"));

    // The book's ledger holds the proceeds; only the settled part is spendable.
    // The buy fills at the ask plus 5 bps, rounded up to the tick: 100.05.
    let spent_by_buy = a("1001.58");
    let net_proceeds = a("1082.01");
    assert_eq!(
        book.sleeve_cash(Sleeve::Cash).unwrap(),
        a("10000")
            .checked_sub(spent_by_buy)
            .unwrap()
            .checked_add(net_proceeds)
            .unwrap()
    );
    assert_eq!(
        book.sleeve_spendable_cash(Sleeve::Cash, sale_at).unwrap(),
        a("8998.42")
    );
    assert_eq!(
        book.sleeve_unsettled_cash(Sleeve::Cash, sale_at).unwrap(),
        net_proceeds
    );

    // 82 units at 110 costs 9,020 plus its fee: more than the settled cash and
    // less than the ledger's cash once the sale settles.
    let units = 82;
    let refusal = book
        .execute_plan(
            sale_at + 60_000,
            &i,
            &quote(sale_at + 60_000, "109.95", "110", 200),
            true,
            units,
            price("110.10"),
            exit(),
            "entry-2",
        )
        .unwrap()
        .unwrap_err();
    assert_eq!(refusal.code(), Refusal::InsufficientCash.code());
    assert_eq!(refusal.facts.cash.as_deref(), Some("8998.42"));

    // The next session spends it.
    let next = sale_at + DAY_MS;
    assert_eq!(
        book.sleeve_spendable_cash(Sleeve::Cash, next).unwrap(),
        book.sleeve_cash(Sleeve::Cash).unwrap()
    );
    book.execute_plan(
        next,
        &i,
        &quote(next, "109.95", "110", 200),
        true,
        units,
        price("110.10"),
        exit(),
        "entry-2",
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
        true,
        10,
        price("100.05"),
        exit(),
        "entry",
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
        true,
        10,
        price("100.05"),
        exit(),
        "entry",
    )
    .unwrap()
    .unwrap();
    book.fills[0].intraday_units = 1;
    assert_eq!(
        book.reconcile().unwrap_err().to_string(),
        "fill_intraday_units"
    );
}
