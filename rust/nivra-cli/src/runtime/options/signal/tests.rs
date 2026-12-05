use super::*;

/// A chain row: mid premium, open interest and whether it can be traded now.
fn row(key: &str, mid: f64, oi: u64, tradable: bool) -> ChainRow {
    let mid_text = mid.to_string();
    let mid_amount = nivra_core::finance::Amount::parse(&mid_text).unwrap();
    ChainRow {
        instrument_key: key.into(),
        option: "call",
        strike: "26000".into(),
        offset: 0,
        lot_size: 65,
        bid: mid_text.clone(),
        ask: mid_text,
        spread_ticks: if tradable { 2 } else { 12 },
        depth_lots: 5,
        quote_age_ms: 100,
        open_interest: Some(oi),
        lot_cash: "6500".into(),
        affordable_lots: 1,
        round_trip_cost_bps: 80.0,
        mid,
        strike_amount: nivra_core::finance::Amount::from_integer(26000),
        bid_amount: mid_amount,
        ask_amount: mid_amount,
        lot_cash_amount: nivra_core::finance::Amount::from_integer(6500),
    }
}

fn chain(spot: f64, expiry_day: bool, rows: Vec<ChainRow>) -> Chain {
    let spot_text = spot.to_string();
    let spot_amount = nivra_core::finance::Amount::parse(&spot_text).unwrap();
    Chain {
        underlying_key: "NSE_INDEX|Nifty 50".into(),
        spot: spot_text,
        spot_age_ms: 10,
        expiry: nivra_core::time::ExchangeDate::parse("2026-10-20").unwrap(),
        days_to_expiry: if expiry_day { 0 } else { 4 },
        expiry_day,
        atm_strike: "26000".into(),
        rows,
        spot_value: spot,
        spot_amount,
        atm_strike_amount: nivra_core::finance::Amount::from_integer(26000),
    }
}

#[test]
fn option_chain_moves_fire_once_from_their_reference_on_tradable_contracts() {
    let settings = SignalSettings::default();
    let mut state = SignalState::default();
    let mut seen = |now, chain: &Chain| -> Vec<(&'static str, String, f64)> {
        state
            .observe(&settings, chain, now, 600, true)
            .into_iter()
            .map(|s| (s.reason, s.instrument_key, s.score))
            .collect()
    };
    let (ce, thin) = ("NSE_FO|26000CE", "NSE_FO|26100CE");
    let start = chain(
        26_000.0,
        false,
        vec![
            row(ce, 100.0, 1_000_000, true),
            row(thin, 60.0, 500_000, false),
        ],
    );
    // The first chain only sets references.
    assert!(seen(1_000, &start).is_empty());
    // Spot +40 bps, the liquid premium +20 % and its OI +15 %. The thin
    // contract moved as much but cannot be traded, so it stays quiet.
    let moved = chain(
        26_104.0,
        false,
        vec![
            row(ce, 120.0, 1_150_000, true),
            row(thin, 75.0, 800_000, false),
        ],
    );
    assert_eq!(
        seen(2_000, &moved),
        [
            ("spot_move", "NSE_INDEX|Nifty 50".into(), 40.0),
            ("premium_move", ce.into(), 2_000.0),
            ("oi_shift", ce.into(), 15.0)
        ]
    );
    // The same chain again: each reference moved to the value it fired on.
    assert!(seen(3_000, &moved).is_empty());
    // Another +20 % inside the cooldown waits; after it, it fires.
    let again = chain(26_104.0, false, vec![row(ce, 144.0, 1_150_000, true)]);
    assert!(seen(4_000, &again).is_empty());
    let later = 2_000 + 10 * 60_000;
    assert_eq!(seen(later, &again), [("premium_move", ce.into(), 2_000.0)]);
    // Once the thin contract tightens, its move since its first sight fires.
    let tight = chain(26_104.0, false, vec![row(thin, 75.0, 500_000, true)]);
    assert_eq!(
        seen(later, &tight),
        [("premium_move", thin.into(), 2_500.0)]
    );
}

#[test]
fn option_signals_respect_the_session_expiry_day_and_tradability() {
    let ce = "NSE_FO|26000CE";
    let start = chain(26_000.0, true, vec![row(ce, 100.0, 1_000_000, true)]);
    let moved = chain(26_104.0, true, vec![row(ce, 100.0, 1_000_000, true)]);
    let count = |open, minute, chain: &Chain| {
        let settings = SignalSettings::default();
        let mut state = SignalState::default();
        state.observe(&settings, &start, 1_000, 600, false);
        state.observe(&settings, chain, 5_000, minute, open).len()
    };
    assert_eq!(count(false, 600, &moved), 0);
    // Expiry day stops raising signals at 13:30.
    assert_eq!(count(true, 810, &moved), 0);
    assert_eq!(count(true, 809, &moved), 1);
    // With no contract to trade, a spot move is not worth recording.
    let illiquid = chain(26_104.0, true, vec![row(ce, 100.0, 1_000_000, false)]);
    assert_eq!(count(true, 600, &illiquid), 0);
}

#[test]
fn option_signal_settings_validate_and_stay_out_of_the_policy_at_their_defaults() {
    use crate::runtime::agent::TriggerSettings;
    let defaults = TriggerSettings::default();
    assert!(defaults.validate());
    assert!(serde_json::to_value(&defaults).unwrap().get("fo").is_none());
    let custom: TriggerSettings =
        serde_json::from_value(json!({"fo":{"spot_move_bps":45.0,"strikes_near":3}})).unwrap();
    assert!(custom.validate());
    assert_eq!(
        serde_json::to_value(&custom).unwrap()["fo"]["strikes_near"],
        3
    );
    for bad in [
        json!({"fo":{"strikes_near":0}}),
        json!({"fo":{"premium_move_bps":0.0}}),
        json!({"fo":{"expiry_day_last_minute":1440}}),
    ] {
        let settings: TriggerSettings = serde_json::from_value(bad).unwrap();
        assert!(!settings.validate());
    }
    for unknown in [
        json!({"fo":{"oi":1}}),
        json!({"fno":{"proximity_bps":50.0}}),
    ] {
        assert!(serde_json::from_value::<TriggerSettings>(unknown).is_err());
    }
}
