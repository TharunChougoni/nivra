//! One paper order fee per sell sweep. A sell that fills across several
//! displayed bid levels is one order, so the fixed per-order charge and the
//! upward rounding step apply once, to the whole executed turnover.

use nivra_core::book::SleeveId;
use nivra_core::execution::{BidLevel, ExitIntent, ExitReason, Instrument, Portfolio, Quote};
use nivra_core::finance::{Amount, CostClass, CostOrder, CostStack, Money, Price, Side};
use nivra_core::market::{InstrumentKind, OptionCatalog, OptionContract};
use nivra_core::sleeve::Allocation;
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
        "intraday_sell_bps": sell_bps,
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
        nivra_core::execution::PlanOrder {
            sleeve: nivra_core::book::SleeveId::CashIntraday,
            buy: true,
            units: 6,
            max_price: price("100"),
            exit: ExitIntent::default(),
            decision: "entry",
        },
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
        nivra_core::execution::PlanOrder {
            sleeve: nivra_core::book::SleeveId::CashIntraday,
            buy: false,
            units: 5,
            max_price: price("90"),
            exit: ExitIntent::default(),
            decision: "exit",
        },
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
        allocation(SleeveId::CashIntraday, "5000"),
        allocation(SleeveId::Options, "5000"),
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
        nivra_core::execution::PlanOrder {
            sleeve: nivra_core::book::SleeveId::Options,
            buy: true,
            units: 130,
            max_price: price("0.05"),
            exit: ExitIntent::default(),
            decision: "entry",
        },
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
    assert_eq!(book.sleeve_cash(SleeveId::Options).unwrap(), a("4976.25"));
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
    assert_eq!(book.sleeve_cash(SleeveId::Options).unwrap(), a("4973.50"));
    book.reconcile().unwrap();
}

#[test]
fn persisted_fills_rebuild_the_one_order_fee() {
    let (mut book, instrument) = cash_book_holding_six();
    book.execute_plan(
        AT,
        &instrument,
        &quote(AT, "100", 2, &[("99", 3)]),
        nivra_core::execution::PlanOrder {
            sleeve: nivra_core::book::SleeveId::CashIntraday,
            buy: false,
            units: 5,
            max_price: price("90"),
            exit: ExitIntent::default(),
            decision: "exit",
        },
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
        nivra_core::execution::PlanOrder {
            sleeve: nivra_core::book::SleeveId::CashIntraday,
            buy: false,
            units: 5,
            max_price: price("90"),
            exit: ExitIntent::default(),
            decision: "exit",
        },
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

#[test]
fn held_option_protects_and_closes_without_catalog_using_segment_fees() {
    use nivra_core::finance::FeeSchedule;
    use nivra_core::market::Segment;

    let example: serde_json::Value = serde_json::from_str(include_str!(
        "../../../packaging/rust/paper-current.example.json"
    ))
    .unwrap();
    let cash_costs: CostStack = serde_json::from_value(example["paper_costs"].clone()).unwrap();
    let fo_costs: CostStack =
        serde_json::from_value(example["paper_costs_by_segment"]["NSE_FO"].clone()).unwrap();
    let schedule =
        FeeSchedule::new(cash_costs.clone()).with_segment(Segment::NseFo, fo_costs.clone());

    let contract = OptionContract {
        key: "NSE_FO|26000CE".into(),
        symbol: "NIFTY 26000 CE 26 NOV 26".into(),
        underlying_key: "NSE_INDEX|Nifty 50".into(),
        underlying_symbol: "NIFTY".into(),
        expiry: ExchangeDate::parse("2026-11-26").unwrap(),
        strike: price("26000"),
        option: InstrumentKind::Call,
        lot_size: 65,
        tick: price("0.05"),
        freeze_quantity: Some(1800),
        weekly: true,
    };
    let instrument = Instrument {
        key: contract.key.clone(),
        symbol: contract.symbol.clone(),
        series: "CE".into(),
        tick: contract.tick,
        etf: false,
    };
    let mut book = Portfolio::with_allocations(vec![
        Allocation {
            at_ms: 0,
            sleeve: SleeveId::CashIntraday,
            amount: a("10000"),
            reason: "fixture".into(),
        },
        Allocation {
            at_ms: 0,
            sleeve: SleeveId::Options,
            amount: a("20000"),
            reason: "fixture".into(),
        },
    ]);
    book.costs = Some(cash_costs);
    book.fee_schedule = Some(schedule.clone());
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
    let ask = Quote {
        bid: price("99.95"),
        ask: price("100"),
        bid_units: 130,
        deeper_bids: Vec::new(),
        ask_units: 130,
        source: AT,
        receipt: AT,
    };
    book.execute_plan(
        AT,
        &instrument,
        &ask,
        nivra_core::execution::PlanOrder {
            sleeve: nivra_core::book::SleeveId::Options,
            buy: true,
            units: 130,
            max_price: price("100.10"),
            exit: ExitIntent {
                stop: Some(price("90")),
                target: Some(price("140")),
                time: None,
            },
            decision: "entry",
        },
    )
    .unwrap()
    .unwrap();
    let entry_fill = book.fills.last().unwrap().clone();
    assert_eq!(entry_fill.costs, fo_costs);

    // Simulate restart: persisted book has no transient catalog (`options: None`).
    let stored = serde_json::to_string(&book).unwrap();
    let mut restarted: Portfolio = serde_json::from_str(&stored).unwrap();
    assert!(restarted.options.is_none());
    assert!(restarted.fee_schedule.is_none());
    restarted.fee_schedule = Some(schedule.clone());
    restarted.reconcile().unwrap();
    assert_eq!(restarted.option_contract(&contract.key), Some(&contract));

    // New buys and add-ons still require a fresh catalog.
    let add_on_refused = restarted
        .execute_plan(
            AT + 500,
            &instrument,
            &Quote {
                source: AT + 500,
                receipt: AT + 500,
                ..ask
            },
            nivra_core::execution::PlanOrder {
                sleeve: nivra_core::book::SleeveId::Options,
                buy: true,
                units: 65,
                max_price: price("100.10"),
                exit: ExitIntent::default(),
                decision: "add-on-without-catalog",
            },
        )
        .unwrap()
        .unwrap_err();
    assert_eq!(add_on_refused.code(), "option_contract_invalid");

    // Stale quote refuses protection even with Position.contract present.
    let stale_at = AT + 3_000;
    restarted
        .protect(
            stale_at,
            &std::collections::BTreeMap::from([(contract.key.clone(), quote(AT, "85", 130, &[]))]),
        )
        .unwrap();
    assert_eq!(restarted.positions[&contract.key].units, 130);
    assert_eq!(restarted.health, "held_quote_stale");

    // Partial protective exit on thin bid depth sells 1 whole lot (65 units),
    // retains the second lot with its stop trigger, and uses NSE_FO costs.
    let partial_at = AT + 1_000;
    let thin = quote(partial_at, "85", 80, &[]);
    restarted
        .protect(
            partial_at,
            &std::collections::BTreeMap::from([(contract.key.clone(), thin)]),
        )
        .unwrap();
    assert_eq!(restarted.positions[&contract.key].units, 65);
    assert_eq!(
        restarted.positions[&contract.key].exit_trigger,
        Some(ExitReason::Stop)
    );
    assert_eq!(restarted.health, "held_exit_depth_insufficient");
    let partial_fill = restarted.fills.last().unwrap().clone();
    assert_eq!(partial_fill.units, 65);
    assert_eq!(partial_fill.costs, fo_costs);
    assert_eq!(partial_fill.exit_reason, Some(ExitReason::Stop));

    // Planned non-lot-multiple sell is still refused (grid preserved).
    let odd_sell = restarted
        .execute_plan(
            partial_at + 100,
            &instrument,
            &quote(partial_at + 100, "85", 65, &[]),
            nivra_core::execution::PlanOrder {
                sleeve: nivra_core::book::SleeveId::Options,
                buy: false,
                units: 10,
                max_price: price("80"),
                exit: ExitIntent::default(),
                decision: "odd-sell",
            },
        )
        .unwrap()
        .unwrap_err();
    assert_eq!(odd_sell.code(), "option_contract_invalid");

    // Second fresh quote flattens the remaining lot with NSE_FO fees.
    let close_at = partial_at + 200;
    restarted
        .protect(
            close_at,
            &std::collections::BTreeMap::from([(
                contract.key.clone(),
                quote(close_at, "85", 65, &[]),
            )]),
        )
        .unwrap();
    assert!(restarted.positions.is_empty());
    assert_eq!(restarted.fills.last().unwrap().costs, fo_costs);
    restarted.reconcile().unwrap();

    // Past expiry with no catalog: sell_protected must fail closed.
    let mut expired: Portfolio = serde_json::from_str(&stored).unwrap();
    expired.fee_schedule = Some(schedule.clone());
    let after_expiry = chrono::DateTime::parse_from_rfc3339("2026-11-27T10:00:00+05:30")
        .unwrap()
        .timestamp_millis();
    assert_eq!(
        expired
            .sell_protected(
                after_expiry,
                &contract.key,
                &quote(after_expiry, "85", 130, &[]),
                ExitReason::Stop,
                None,
            )
            .unwrap_err()
            .to_string(),
        "option_contract_invalid"
    );

    // Legacy held option with no Position.contract and no catalog: fail closed.
    let mut legacy: Portfolio = serde_json::from_str(&stored).unwrap();
    legacy.fee_schedule = Some(schedule);
    legacy.positions.get_mut(&contract.key).unwrap().contract = None;
    assert_eq!(
        legacy
            .sell_protected(
                partial_at,
                &contract.key,
                &quote(partial_at, "85", 130, &[]),
                ExitReason::Stop,
                None,
            )
            .unwrap_err()
            .to_string(),
        "option_contract_unknown"
    );
}
