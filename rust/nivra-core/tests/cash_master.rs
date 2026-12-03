use nivra_core::{
    decision::{CashDecision, CashMaster, ReceiptPolicy},
    execution::{Instrument, Portfolio},
    finance::Price,
};
use std::collections::BTreeMap;

#[test]
fn cash_decisions_bind_the_dated_terms_and_exclude_options() {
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
    assert!(CashMaster::at(at, &[option]).is_err());
    let original = [cash.clone()];
    let master = CashMaster::at(at, &original).unwrap();
    let mut changed = cash.clone();
    changed.tick = Price::parse("0.10").unwrap();
    assert_ne!(
        CashMaster::at(at, &[changed]).unwrap().revision(),
        master.revision()
    );
    let tomorrow = at + 86_400_000;
    assert_ne!(
        CashMaster::at(tomorrow, &original).unwrap().revision(),
        master.revision()
    );
    let result = CashDecision {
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
        "cash_master_session_changed"
    );
}
