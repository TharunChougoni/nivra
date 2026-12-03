use nivra_core::{
    finance::{Amount, Money, Price},
    futures::{Effect, FuturesBook, FuturesEvent, FuturesInput},
};
use serde_json::{Value, json};

fn input() -> FuturesInput {
    serde_json::from_value(json!({
        "version": 1,
        "capital": "1000",
        "underlying_key": "NSE_INDEX|FIXTURE",
        "underlying_symbol": "FIXTURE",
        "calendar": {
            "source": "fixture", "valid_from": "2026-11-23", "valid_to": "2026-11-27",
            "synthetic": true
        },
        "contracts": [
            {"key":"NSE_FO|FIRST","symbol":"FIXTURE NOV","kind":"future","lot_size":10,
             "tick_size":"0.05","version":"fixture-terms-1","expiry":"2026-11-25",
             "underlying":"FIXTURE"},
            {"key":"NSE_FO|SECOND","symbol":"FIXTURE DEC","kind":"future","lot_size":10,
             "tick_size":"0.05","version":"fixture-terms-2","expiry":"2026-12-31",
             "underlying":"FIXTURE"}
        ]
    }))
    .unwrap()
}

fn event(id: &str, at: i64, data: Value) -> FuturesEvent {
    serde_json::from_value(json!({"id": id, "at_ms": at, "event": data})).unwrap()
}

fn margin(id: &str, at: i64, key: &str, per_contract: u64) -> FuturesEvent {
    event(
        id,
        at,
        json!({"kind":"margin","contract":key,"per_contract":per_contract,"source":"fixture-margin"}),
    )
}

fn order(id: &str, at: i64, key: &str, contracts: i64, price: u64, depth: u64) -> FuturesEvent {
    event(
        id,
        at,
        json!({
            "kind":"order","contract":key,"contracts":contracts,"limit":price,"fees":"1",
            "quote":{"bid":price,"ask":price,"bid_units":depth,"ask_units":depth,
                     "source":at-100,"receipt":at-50}
        }),
    )
}

fn settlement(id: &str, at: i64, key: &str, close: u64, final_price: bool) -> FuturesEvent {
    event(
        id,
        at,
        json!({
            "kind":"settlement","contract":key,"price":close,"source":"fixture-settlement",
            "reference_key":if final_price { "NSE_INDEX|FIXTURE" } else { key },
        }),
    )
}

#[test]
fn futures_settle_signed_lots_and_roll_against_separate_receipts() {
    let open = 1_795_578_600_000_i64 - 86_400_000;
    let close = open + 6 * 3_600_000 + 11 * 60_000;
    let day = 86_400_000;
    let mut book = FuturesBook::new(input()).unwrap();
    assert_eq!(
        book.apply(order("unfunded", open, "NSE_FO|FIRST", 1, 100, 10))
            .unwrap_err()
            .to_string(),
        "futures_margin_unavailable"
    );
    let events = [
        margin("m1", open - 1, "NSE_FO|FIRST", 200),
        order("long", open, "NSE_FO|FIRST", 2, 100, 20),
        settlement("mark", close, "NSE_FO|FIRST", 103, false),
        margin("m2", open + day - 2, "NSE_FO|SECOND", 200),
        margin("m3", open + day - 1, "NSE_FO|FIRST", 600),
        order("partial-close", open + day, "NSE_FO|FIRST", -2, 101, 10),
        order("open-next", open + day + 1, "NSE_FO|SECOND", -1, 105, 10),
        settlement("expiry", close + day, "NSE_FO|FIRST", 104, true),
        settlement("short-mark", close + day + 1, "NSE_FO|SECOND", 102, false),
    ];
    for event in &events[..4] {
        book.apply(event.clone()).unwrap();
    }
    assert_eq!(
        book.report().unwrap().collateral,
        Amount::from_integer(1059)
    );
    let missing = book.report().unwrap();
    assert_eq!(missing.missing_margin, ["NSE_FO|FIRST"]);
    assert_eq!(missing.available, None);
    book.apply(events[4].clone()).unwrap();
    assert_eq!(book.report().unwrap().margin_deficit, Some(true));
    assert!(
        book.apply(order("more", open + day - 1, "NSE_FO|FIRST", 1, 100, 10))
            .is_err()
    );
    assert_eq!(
        book.apply(events[5].clone()).unwrap(),
        Some(Effect::Fill {
            contracts: -1,
            price: Price::parse("101").unwrap(),
            realised: Amount::from_integer(-20),
            fees: Money::parse("1").unwrap(),
        })
    );
    let intraday = book.report().unwrap();
    assert_eq!(intraday.collateral, Amount::from_integer(1058));
    assert_eq!(intraday.unsettled_realised, Amount::from_integer(-20));
    assert_eq!(intraday.available, Some(Amount::from_integer(438)));
    assert_eq!(intraday.positions.get("NSE_FO|FIRST"), Some(&1));
    assert!(!intraday.positions.contains_key("NSE_FO|SECOND"));
    let mut partial = FuturesBook::new(input()).unwrap();
    for event in &events[..6] {
        partial.apply(event.clone()).unwrap();
    }
    assert_eq!(partial.report().unwrap(), intraday);
    for event in &events[6..8] {
        book.apply(event.clone()).unwrap();
    }
    let after_expiry = book.report().unwrap();
    assert_eq!(after_expiry.collateral, Amount::from_integer(1047));
    assert_eq!(after_expiry.unsettled_realised, Amount::ZERO);
    assert!(!after_expiry.positions.contains_key("NSE_FO|FIRST"));
    assert_eq!(
        book.apply(margin("skipped", open + 2 * day, "NSE_FO|SECOND", 200))
            .unwrap_err()
            .to_string(),
        "futures_settlement_missing"
    );
    assert_eq!(
        book.apply(settlement(
            "bad-source",
            close + day + 1,
            "NSE_FO|SECOND",
            102,
            true
        ))
        .unwrap_err()
        .to_string(),
        "futures_settlement_authority_invalid"
    );
    let mut resumed = FuturesBook::new(input()).unwrap();
    for event in &events[..8] {
        resumed.apply(event.clone()).unwrap();
    }
    assert_eq!(resumed.report().unwrap(), after_expiry);
    assert!(resumed.apply(events[7].clone()).unwrap().is_none());
    resumed.apply(events[8].clone()).unwrap();
    let report = resumed.report().unwrap();
    assert_eq!(report.collateral, Amount::from_integer(1077));
    assert_eq!(report.reserved, Some(Amount::from_integer(200)));
    assert_eq!(report.positions["NSE_FO|SECOND"], -1);
}
