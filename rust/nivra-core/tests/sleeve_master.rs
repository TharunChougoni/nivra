use nivra_core::{
    book::SleeveId,
    decision::{ReceiptPolicy, SleeveDecision, SleeveMaster},
    execution::{Instrument, Portfolio},
    finance::Price,
};
use std::collections::BTreeMap;

#[test]
fn sleeve_decisions_bind_the_dated_terms_and_exclude_the_other_segment() {
    let at = 1_795_578_600_000;
    let cash = Instrument {
        key: "NSE_EQ|FIXTURE".into(),
        symbol: "FIXTURE".into(),
        series: "EQ".into(),
        tick: Price::parse("0.05").unwrap(),
        etf: false,
    };
    let mut option = cash.clone();
    option.key = "NSE_FO|FIXTURE".into();
    assert!(SleeveMaster::at(SleeveId::Options, at, std::slice::from_ref(&cash)).is_err());
    assert!(SleeveMaster::at(SleeveId::Options, at, std::slice::from_ref(&option)).is_ok());
    assert!(SleeveMaster::at(SleeveId::CashIntraday, at, &[option]).is_err());
    let original = [cash.clone()];
    let master = SleeveMaster::at(SleeveId::CashIntraday, at, &original).unwrap();
    let mut changed = cash.clone();
    changed.tick = Price::parse("0.10").unwrap();
    assert_ne!(
        SleeveMaster::at(SleeveId::CashIntraday, at, &[changed])
            .unwrap()
            .revision(),
        master.revision()
    );
    let tomorrow = at + 86_400_000;
    assert_ne!(
        SleeveMaster::at(SleeveId::CashIntraday, tomorrow, &original)
            .unwrap()
            .revision(),
        master.revision()
    );
    let result = SleeveDecision {
        book: Portfolio::new(),
        master,
        observed_quotes: BTreeMap::new(),
        intents: Vec::new(),
        run: "fallback:fixture",
        buy_gate: None,
        decision_at_ms: tomorrow,
        receipt_policy: ReceiptPolicy::paper(),
    }
    .evaluate(|_| None, &|| tomorrow);
    assert_eq!(
        result.err().unwrap().to_string(),
        "sleeve_master_session_changed"
    );
}

#[test]
fn pending_option_entry_cannot_outlive_contract_terms() {
    use nivra_core::{
        decision::OptionEntryTerms,
        market::{OptionCatalog, OptionContract},
        time::ExchangeDate,
    };
    use serde_json::json;

    let session = ExchangeDate::parse("2026-11-24").unwrap();
    let contract: OptionContract = serde_json::from_value(json!({
        "key":"NSE_FO|FIXTURE", "symbol":"NIFTY FIXTURE", "underlying_key":"NSE_INDEX|Nifty 50",
        "underlying_symbol":"NIFTY", "expiry":"2026-11-25", "strike":"25000",
        "option":"call", "lot_size":65, "tick":"0.05", "weekly":true
    }))
    .unwrap();
    let catalog = |contract: OptionContract| {
        OptionCatalog::try_new(
            session,
            "NSE_INDEX|Nifty 50",
            "NIFTY",
            contract.expiry,
            Price::parse("25000").unwrap(),
            [contract],
        )
        .unwrap()
    };
    let before = catalog(contract.clone());
    let terms = OptionEntryTerms::capture(&before, &contract.key).unwrap();
    assert!(terms.matches(Some(&before), session, &contract.key));
    let key = contract.key.clone();
    let mut changed = contract;
    changed.lot_size = 130;
    assert!(!terms.matches(Some(&catalog(changed)), session, &key));
    assert!(!terms.matches(None, session, &key));
}
