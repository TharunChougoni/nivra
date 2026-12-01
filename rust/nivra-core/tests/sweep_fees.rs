//! One paper order fee per sell sweep. A sell that fills across several
//! displayed bid levels is one order, so the fixed per-order charge and the
//! upward rounding step apply once, to the whole executed turnover.

use nivra_core::execution::{BidLevel, ExitIntent, ExitReason, Instrument, Portfolio, Quote};
use nivra_core::finance::{Amount, CostClass, CostOrder, CostStack, Money, Price, Side};
use nivra_core::market::{InstrumentKind, OptionCatalog, OptionContract};
use nivra_core::sleeve::{Allocation, Sleeve};
use nivra_core::time::ExchangeDate;

const AT: i64 = 1_795_066_200_000; // 2026-11-19 11:00 IST

fn a(text: &str) -> Amount {
    Amount::parse(text).unwrap()
}

fn price(text: &str) -> Price {
    Price::parse(text).unwrap()
}

fn costs(per_order: &str, sell_bps: &str) -> CostStack {
    let rates = serde_json::json!({
        "delivery_buy_bps": "0", "delivery_sell_bps": sell_bps,
        "intraday_buy_bps": "0", "intraday_sell_bps": sell_bps,
    });
    serde_json::from_value(serde_json::json!({
        "brokerage_per_order": per_order,
        "brokerage_bps": "0",
        "exchange_bps": "0",
        "sebi_bps": "0",
        "stamp_duty_buy_bps": "0",
        "gst_bps": "0",
        "dp_charge_per_sell": "0",
        "stt": {"equity": rates.clone(), "etf": rates.clone(), "option": rates},
        "stt_rounding": "exact",
        "slippage_bps": "0",
        "rounding_increment": "0.01",
    }))
    .unwrap()
}

fn quote(at: i64, bid: &str, bid_units: u64, deeper: &[(&str, u64)]) -> Quote {
    Quote {
        bid: price(bid),
        ask: price(bid),
        bid_units,
        deeper_bids: deeper
            .iter()
            .map(|(level, units)| BidLevel {
                price: price(level),
                units: *units,
            })
            .collect(),
        ask_units: 0,
        source: at,
        receipt: at,
    }
}

fn stock() -> Instrument {
    Instrument {
        key: "NSE_EQ|INE000000001".into(),
        symbol: "FIXTURE".into(),
        series: "EQ".into(),
        tick: price("0.05"),
        etf: false,
    }
}

/// A cash book holding six units bought at 100 in an order that paid 5.
fn cash_book_holding_six() -> (Portfolio, Instrument) {
    let (instrument, q) = (stock(), quote(AT, "100", 10, &[]));
    let mut book = Portfolio::with_capital(a("5000"));
    book.costs = Some(costs("5", "100"));
    book.execute_plan(
        AT,
        &instrument,
        &Quote {
            ask: price("100"),
            ask_units: 10,
            ..q
        },
        true,
        6,
        price("100"),
        ExitIntent::default(),
        "entry",
    )
    .unwrap()
    .unwrap();
    (book, instrument)
}

#[test]
fn a_sell_sweep_pays_one_order_fee_on_its_whole_turnover() {
    let (mut book, instrument) = cash_book_holding_six();
    assert_eq!(book.cash, a("4395"));
    let sweep = quote(AT, "100", 2, &[("99", 3)]);
    book.execute_plan(
        AT,
        &instrument,
        &sweep,
        false,
        5,
        price("90"),
        ExitIntent::default(),
        "exit",
    )
    .unwrap()
    .unwrap();

    let fills = &book.fills[1..];
    assert_eq!(
        fills
            .iter()
            .map(|fill| (fill.expected_price, fill.price, fill.units))
            .collect::<Vec<_>>(),
        [
            (price("100"), price("100"), 2),
            (price("99"), price("99"), 3)
        ],
        "each level keeps its own execution price and quantity"
    );
    let charged = fills
        .iter()
        .try_fold(Amount::ZERO, |sum, fill| sum.checked_add(fill.fee))
        .unwrap();
    let order = book
        .costs
        .as_ref()
        .unwrap()
        .charge(CostOrder::delivery(
            Side::Sell,
            CostClass::Equity,
            Money::try_from(a("497")).unwrap(),
        ))
        .unwrap()
        .amount();
    assert_eq!(order, a("9.97"), "one fee on the swept turnover");
    assert_eq!(charged, order, "the fills carry that one fee");
    assert_eq!(book.cash, a("4882.03"));
    assert_eq!(book.positions[&instrument.key].units, 1);
    book.reconcile().unwrap();
}

struct OptionBook {
    book: Portfolio,
    key: String,
    lot: u64,
}

/// An option sleeve holding two lots of one Nifty call, bought at 0.05.
fn option_book() -> OptionBook {
    let contract = OptionContract {
        key: "NSE_FO|26000CE".into(),
        symbol: "NIFTY 26000 CE 24 NOV 26".into(),
        underlying_key: "NSE_INDEX|Nifty 50".into(),
        underlying_symbol: "NIFTY".into(),
        expiry: ExchangeDate::parse("2026-11-24").unwrap(),
        strike: price("26000"),
        option: InstrumentKind::Call,
        lot_size: 65,
        tick: price("0.05"),
        freeze_quantity: None,
        weekly: true,
    };
    let allocation = |sleeve, amount| Allocation {
        at_ms: 0,
        sleeve,
        amount: a(amount),
        reason: "fixture".into(),
    };
    let mut book = Portfolio::with_allocations(vec![
        allocation(Sleeve::Cash, "5000"),
        allocation(Sleeve::Options, "5000"),
    ]);
    book.costs = Some(costs("20", "0"));
    book.options = Some(
        OptionCatalog::try_new(
            ExchangeDate::parse("2026-11-19").unwrap(),
            "NSE_INDEX|Nifty 50",
            "NIFTY",
            contract.expiry,
            price("26000"),
            [contract.clone()],
        )
        .unwrap(),
    );
    let instrument = Instrument {
        key: contract.key.clone(),
        symbol: contract.symbol.clone(),
        series: "FO".into(),
        tick: contract.tick,
        etf: false,
    };
    let ask = Quote {
        bid: price("0.05"),
        ask: price("0.05"),
        bid_units: 0,
        deeper_bids: Vec::new(),
        ask_units: 130,
        source: AT,
        receipt: AT,
    };
    book.execute_plan(
        AT,
        &instrument,
        &ask,
        true,
        130,
        price("0.05"),
        ExitIntent::default(),
        "entry",
    )
    .unwrap()
    .unwrap();
    OptionBook {
        book,
        key: contract.key,
        lot: contract.lot_size,
    }
}

#[test]
fn an_option_sweep_takes_its_fixed_fee_from_the_whole_order() {
    // Best bid 0.30 pays 19.50, below the 20 order fee; the 0.05 level adds
    // 3.25, so the 22.75 order covers its own fee and returns 2.75.
    let OptionBook { mut book, key, lot } = option_book();
    let exit = quote(AT, "0.30", lot, &[("0.05", lot)]);
    assert!(
        book.sell_protected(AT, &key, &exit, ExitReason::Stop, None)
            .unwrap()
    );
    let fills = &book.fills[1..];
    assert_eq!(
        fills
            .iter()
            .map(|fill| (fill.expected_price, fill.units))
            .collect::<Vec<_>>(),
        [(price("0.30"), lot), (price("0.05"), lot)]
    );
    let charged = fills
        .iter()
        .try_fold(Amount::ZERO, |sum, fill| sum.checked_add(fill.fee))
        .unwrap();
    assert_eq!(charged, a("20"));
    assert!(!fills.iter().any(|fill| fill.fee_capped_at_proceeds));
    assert_eq!(book.cash, a("9976.25"));
    assert_eq!(book.sleeve_cash(Sleeve::Options).unwrap(), a("4976.25"));
    book.reconcile().unwrap();
}

#[test]
fn a_worthless_option_sweep_returns_nothing_and_charges_no_cash() {
    // Both lots bid 0.05: the 6.50 order cannot pay its 20 fee, so it
    // returns zero net proceeds instead of a negative one.
    let OptionBook { mut book, key, lot } = option_book();
    let before = book.cash;
    let exit = quote(AT, "0.05", lot, &[("0.05", lot)]);
    assert!(
        book.sell_protected(AT, &key, &exit, ExitReason::Stop, None)
            .unwrap()
    );
    let fills = &book.fills[1..];
    assert!(fills.iter().all(|fill| {
        fill.fee_capped_at_proceeds
            && fill.fee
                == fill
                    .price
                    .amount()
                    .checked_mul(Amount::from_unsigned(fill.units))
                    .unwrap()
    }));
    assert_eq!(book.cash, before);
    assert_eq!(book.sleeve_cash(Sleeve::Options).unwrap(), a("4973.50"));
    book.reconcile().unwrap();
}

#[test]
fn persisted_fills_rebuild_the_one_order_fee() {
    let (mut book, instrument) = cash_book_holding_six();
    book.execute_plan(
        AT,
        &instrument,
        &quote(AT, "100", 2, &[("99", 3)]),
        false,
        5,
        price("90"),
        ExitIntent::default(),
        "exit",
    )
    .unwrap()
    .unwrap();
    let stored = serde_json::to_string(&book).unwrap();
    let reloaded: Portfolio = serde_json::from_str(&stored).unwrap();
    reloaded.reconcile().unwrap();
    let json: serde_json::Value = serde_json::from_str(&stored).unwrap();
    let sweeps: Vec<&serde_json::Value> = json["fills"].as_array().unwrap()[1..]
        .iter()
        .map(|fill| &fill["sweep"])
        .collect();
    assert_eq!(
        sweeps.len(),
        2,
        "both levels record the order they paid for"
    );
    assert!(
        sweeps
            .iter()
            .all(|sweep| sweep["turnover"] == serde_json::json!("497")
                && sweep["fee"] == serde_json::json!("9.97")
                && sweep["levels"] == serde_json::json!(2))
    );
    let charged = reloaded.fills[1..]
        .iter()
        .try_fold(Amount::ZERO, |sum, fill| sum.checked_add(fill.fee))
        .unwrap();
    assert_eq!(charged, a("9.97"), "the fills carry the order fee once");
    assert_eq!(reloaded.cash, a("4882.03"));
    let mut tampered = json.clone();
    tampered["fills"][1]["fee"] = serde_json::json!("1.00");
    let broken: Portfolio = serde_json::from_value(tampered).unwrap();
    assert!(
        broken.reconcile().is_err(),
        "a fill cannot keep a fee the order did not pay"
    );
    let mut rewritten = json;
    rewritten["fills"][2]["sweep"]["turnover"] = serde_json::json!("1");
    let broken: Portfolio = serde_json::from_value(rewritten).unwrap();
    assert!(broken.reconcile().is_err(), "levels share one turnover");
}

#[test]
fn a_journal_written_before_sweeps_still_reconciles() {
    // A book saved before sweeps shared one order fee charged the fixed fee on
    // every level and recorded no `sweep`. Those fills stay valid: each one is
    // charged as an order of its own.
    let (mut book, instrument) = cash_book_holding_six();
    book.execute_plan(
        AT,
        &instrument,
        &quote(AT, "100", 2, &[("99", 3)]),
        false,
        5,
        price("90"),
        ExitIntent::default(),
        "exit",
    )
    .unwrap()
    .unwrap();
    let policy = book.costs.clone().unwrap();
    let mut cash = book.allocation().unwrap();
    let mut stored = serde_json::to_value(&book).unwrap();
    for fill in stored["fills"].as_array_mut().unwrap() {
        let buy = fill["buy"].as_bool().unwrap();
        let units = fill["units"].as_u64().unwrap();
        let turnover = price(fill["price"].as_str().unwrap())
            .amount()
            .checked_mul(Amount::from_unsigned(units))
            .unwrap();
        let fee = policy
            .charge(CostOrder::delivery(
                if buy { Side::Buy } else { Side::Sell },
                CostClass::Equity,
                Money::try_from(turnover).unwrap(),
            ))
            .unwrap()
            .amount();
        fill["fee"] = serde_json::to_value(fee).unwrap();
        fill.as_object_mut().unwrap().remove("sweep");
        cash = if buy {
            cash.checked_sub(turnover.checked_add(fee).unwrap())
                .unwrap()
        } else {
            cash.checked_add(turnover.checked_sub(fee).unwrap())
                .unwrap()
        };
    }
    stored["cash"] = serde_json::to_value(cash).unwrap();
    let legacy: Portfolio = serde_json::from_value(stored).unwrap();
    legacy.reconcile().unwrap();
    assert_eq!(
        legacy.cash,
        a("4877.03"),
        "the old journal keeps its per-level charges"
    );
}
