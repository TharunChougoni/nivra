use super::*;

const DAY: i64 = 86_400_000;
/// 2026-10-20 in IST, the fixture's weekly expiry.
const WEEKLY: i64 = 1_792_454_400_000;

fn row(key: &str, kind: &str, strike: u64, expiry: i64, underlying: &str) -> Value {
    json!({
        "segment":"NSE_FO","exchange":"NSE","instrument_type":kind,
        "instrument_key":key,"trading_symbol":format!("{key} {kind}"),
        "underlying_key":underlying,"strike_price":strike,"expiry":expiry,
        "lot_size":65,"tick_size":5,"weekly":kind != "FUT"
    })
}

/// The shared BOD fixture plus futures, a second expiry, a second family,
/// an expired contract, an unconfigured underlying and a cash row.
fn bod() -> Vec<u8> {
    let mut rows: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../../../fixtures/options/nse-bod-options.json"
    ))
    .unwrap();
    let nifty = "NSE_INDEX|Nifty 50";
    let bank = "NSE_INDEX|Nifty Bank";
    for strike in [25_900, 26_000, 26_100] {
        for kind in ["CE", "PE"] {
            rows.push(row(
                &format!("NSE_FO|N{strike}{kind}W2"),
                kind,
                strike,
                WEEKLY + 7 * DAY,
                nifty,
            ));
            // A third expiry is beyond `option_expiries`.
            rows.push(row(
                &format!("NSE_FO|N{strike}{kind}W3"),
                kind,
                strike,
                WEEKLY + 14 * DAY,
                nifty,
            ));
        }
    }
    for (key, days) in [("NFUT1", 8), ("NFUT2", 36), ("NFUT3", 64)] {
        rows.push(row(
            &format!("NSE_FO|{key}"),
            "FUT",
            0,
            WEEKLY + days * DAY,
            nifty,
        ));
    }
    rows.push(row("NSE_FO|EXPIRED", "CE", 26_000, WEEKLY - 7 * DAY, nifty));
    rows.push(row(
        "NSE_FO|IT26000CE",
        "CE",
        26_000,
        WEEKLY,
        "NSE_INDEX|Nifty IT",
    ));
    for strike in [59_800, 59_900, 60_000, 60_100, 60_200] {
        rows.push(row(
            &format!("NSE_FO|B{strike}CE"),
            "CE",
            strike,
            WEEKLY + 8 * DAY,
            bank,
        ));
    }
    rows.push(row("NSE_FO|BFUT1", "FUT", 0, WEEKLY + 8 * DAY, bank));
    let mut bad_tick = row("NSE_FO|BADTICK", "CE", 26_000, WEEKLY, nifty);
    bad_tick["tick_size"] = json!(0);
    rows.push(bad_tick);
    rows.push(json!({"segment":"NSE_EQ","exchange":"NSE","instrument_key":"NSE_EQ|INE0","underlying_key":nifty}));
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(
        &mut encoder,
        serde_json::to_string(&rows).unwrap().as_bytes(),
    )
    .unwrap();
    encoder.finish().unwrap()
}

fn settings() -> Derivatives {
    Derivatives {
        underlyings: vec!["NSE_INDEX|Nifty 50".into(), "NSE_INDEX|Nifty Bank".into()],
        strikes_each_side: 1,
        option_expiries: 2,
        future_expiries: 2,
    }
}

fn spots(nifty: &str, bank: &str) -> BTreeMap<String, Price> {
    BTreeMap::from([
        ("NSE_INDEX|Nifty 50".into(), Price::parse(nifty).unwrap()),
        ("NSE_INDEX|Nifty Bank".into(), Price::parse(bank).unwrap()),
    ])
}

#[test]
fn families_take_bod_keys_near_the_money_for_the_nearest_expiries() {
    let session = ExchangeDate::parse("2026-10-16").unwrap();
    let settings = settings();
    let contracts = read_bod(&bod(), &settings.underlyings, session).unwrap();
    let keys: BTreeSet<_> = contracts.iter().map(|c| c.key.as_str()).collect();
    // Nothing expired, unconfigured, invalid or outside NSE_FO is kept.
    for refused in [
        "NSE_FO|EXPIRED",
        "NSE_FO|IT26000CE",
        "NSE_FO|BADTICK",
        "NSE_EQ|INE0",
    ] {
        assert!(!keys.contains(refused), "{refused}");
    }
    let fixture = contracts
        .iter()
        .find(|c| c.key == "NSE_FO|26000CE")
        .unwrap();
    assert_eq!(fixture.kind, Kind::Call);
    assert_eq!(fixture.expiry, ExchangeDate::parse("2026-10-20").unwrap());
    assert_eq!(fixture.strike, Some(Price::parse("26000").unwrap()));
    assert_eq!(fixture.tick, Price::parse("0.05").unwrap());
    assert_eq!(fixture.lot_size, 65);

    let mut families = Families::new(&settings, contracts, session);
    let selected = families.select(&spots("26010", "60040"));
    let nifty = &selected[0];
    assert_eq!(nifty.underlying, "NSE_INDEX|Nifty 50");
    assert_eq!(nifty.futures, ["NSE_FO|NFUT1", "NSE_FO|NFUT2"]);
    // Nearest strike first, then one strike each side, calls before puts,
    // for the two nearest expiries only.
    assert_eq!(
        nifty.options,
        [
            "NSE_FO|26000CE",
            "NSE_FO|26000PE",
            "NSE_FO|25950CE",
            "NSE_FO|25950PE",
            "NSE_FO|26050CE",
            "NSE_FO|26050PE",
            "NSE_FO|N26000CEW2",
            "NSE_FO|N26000PEW2",
            "NSE_FO|N25900CEW2",
            "NSE_FO|N25900PEW2",
            "NSE_FO|N26100CEW2",
            "NSE_FO|N26100PEW2",
        ]
    );
    let bank = &selected[1];
    assert_eq!(bank.futures, ["NSE_FO|BFUT1"]);
    assert_eq!(
        bank.options,
        ["NSE_FO|B60000CE", "NSE_FO|B59900CE", "NSE_FO|B60100CE"]
    );

    // A spot one strike away keeps the window; two strikes away moves it.
    let held = families.select(&spots("26060", "60040"));
    assert_eq!(held[0].options[0], "NSE_FO|26000CE");
    let moved = families.select(&spots("26100", "60040"));
    assert_eq!(moved[0].options[0], "NSE_FO|26100CE");

    // Without a spot the options wait; futures still stream.
    let waiting = families.select(&BTreeMap::new());
    assert!(waiting.iter().all(|family| family.options.is_empty()));
    assert_eq!(waiting[0].futures.len(), 2);

    // Context carries contract terms from the BOD and only pushed prices: a
    // fresh touch shows its bid and ask, a stale one only its last price.
    let receipt = millis();
    let pushed = |receipt| {
        let mut point = crate::runtime::market_feed::wire::tests::option_point(receipt);
        point.open_interest = Some(4_250_000);
        point
    };
    let points = BTreeMap::from([
        ("NSE_FO|NFUT1".to_owned(), pushed(receipt)),
        ("NSE_FO|26000PE".to_owned(), pushed(receipt - 10_000)),
    ]);
    let context = context(
        &families.contracts(),
        &selected,
        &points,
        receipt,
        session,
        0,
    );
    assert_eq!(context["tradeable"], false);
    let future = &context["families"][0]["futures"][0];
    assert_eq!(future["symbol"], "NSE_FO|NFUT1 FUT");
    assert_eq!(future["ltp"], "120");
    assert_eq!(future["bid"], "119.95");
    assert_eq!(future["open_interest"], 4_250_000);
    assert_eq!(context["families"][0]["futures"][1]["ltp"], Value::Null);
    let chains = &context["families"][0]["options"];
    assert_eq!(chains.as_array().unwrap().len(), 2);
    assert_eq!(chains[0]["expiry"], "2026-10-20");
    assert_eq!(chains[0]["lot_size"], 65);
    let rows = chains[0]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    // [strike, call ltp/bid/ask/oi, put ltp/bid/ask/oi]; the stale put keeps
    // its last price and open interest but shows no touch.
    assert_eq!(
        rows[1],
        json!([
            "26000", null, null, null, null, "120", null, null, 4_250_000
        ])
    );
}

#[test]
fn a_missing_or_oversized_bod_never_invents_contracts() {
    let session = ExchangeDate::parse("2026-10-16").unwrap();
    let underlyings = settings().underlyings;
    assert!(read_bod(b"not gzip", &underlyings, session).is_err());
    let huge = vec![0u8; MAX_BOD_BYTES as usize + 1];
    assert!(read_bod(&huge, &underlyings, session).is_err());
    let dir = tempfile::tempdir().unwrap();
    let c = crate::runtime::tests::config(dir.path());
    assert_eq!(
        Families::load(&c, &settings())
            .err()
            .map(|e| failure_code(e.as_ref())),
        Some("feed_bod_unavailable".into())
    );
}

fn gzip(text: &str) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut encoder, text.as_bytes()).unwrap();
    encoder.finish().unwrap()
}

/// A derivative contract's tick, lot and suspension come from the session's
/// dated master, never from whatever file is lying in the directory. The
/// manifest records the session and the file hashes; a BOD for another day,
/// a BOD that changed after preparation and a suspended contract are all
/// refused instead of being streamed as live context (#76).
#[test]
fn a_bod_that_is_not_the_sessions_master_never_supplies_contracts() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = crate::runtime::tests::config(dir.path());
    c.session = "2026-10-16".parse().unwrap();
    let bod = bod();
    let suspended = gzip("[]");
    fs::write(c.directory.join("upstox-NSE.json.gz"), &bod).unwrap();
    fs::write(c.directory.join("upstox-suspended.json.gz"), &suspended).unwrap();
    let manifest = |session: &str, bod_hash: &str, suspended_hash: &str| {
        json!({
            "session":session,"file_date":session,
            "source_hashes":{
                "upstox_nse_bod_sha256":bod_hash,
                "upstox_suspended_bod_sha256":suspended_hash
            }
        })
        .to_string()
    };
    // A master prepared for another session cannot date today's ticks.
    fs::write(
        c.directory.join("wide-universe.json"),
        manifest("2026-10-15", &digest(&bod), &digest(&suspended)),
    )
    .unwrap();
    assert_eq!(
        Families::load(&c, &settings())
            .err()
            .map(|e| failure_code(e.as_ref())),
        Some("feed_bod_session_mismatch".into())
    );
    // A file that changed after the session recorded it is not the master.
    fs::write(
        c.directory.join("wide-universe.json"),
        manifest("2026-10-16", &"0".repeat(64), &digest(&suspended)),
    )
    .unwrap();
    assert_eq!(
        Families::load(&c, &settings())
            .err()
            .map(|e| failure_code(e.as_ref())),
        Some("feed_bod_master_changed".into())
    );
    // The session's own master always carries its date.
    fs::write(
        c.directory.join("wide-universe.json"),
        manifest("2026-10-16", &digest(&bod), &digest(&suspended)),
    )
    .unwrap();
    let families = Families::load(&c, &settings()).unwrap();
    assert_eq!(
        families.session(),
        ExchangeDate::parse("2026-10-16").unwrap()
    );
    assert_eq!(families.suspended_contracts(), 0);
    assert!(families.contracts().contains_key("NSE_FO|NFUT1"));
    // A suspended contract is recorded and never streamed, sized or traded.
    let blocked = gzip(
        &json!([{"segment":"NSE_FO","instrument_type":"FUT","instrument_key":"NSE_FO|NFUT1"}])
            .to_string(),
    );
    fs::write(c.directory.join("upstox-suspended.json.gz"), &blocked).unwrap();
    fs::write(
        c.directory.join("wide-universe.json"),
        manifest("2026-10-16", &digest(&bod), &digest(&blocked)),
    )
    .unwrap();
    let families = Families::load(&c, &settings()).unwrap();
    assert_eq!(families.suspended_contracts(), 1);
    assert!(!families.contracts().contains_key("NSE_FO|NFUT1"));
}
