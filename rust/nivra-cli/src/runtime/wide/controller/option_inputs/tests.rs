use super::*;
use crate::runtime::options::chain::tests::catalog;
use nivra_core::intraday::{Clock, Features, Levels, Receipt};
use nivra_core::time::ExchangeDate;
use std::os::unix::fs::PermissionsExt;

fn point(price: &str, depth: Option<(&str, &str)>, at: i64) -> market_feed::Point {
    market_feed::Point {
        price: Price::parse(price).unwrap(),
        source: at,
        receipt: at,
        sequence: 0,
        last_trade: at,
        prior_close: None,
        depth: depth.map(|(bid, ask)| {
            Features::reduce(Receipt {
                clock: Clock::at(at, at),
                touch: Some(Quote {
                    bid: Price::parse(bid).unwrap(),
                    ask: Price::parse(ask).unwrap(),
                    bid_units: 650,
                    deeper_bids: Vec::new(),
                    ask_units: 650,
                    source: at,
                    receipt: at,
                }),
                vwap: None,
                volume: None,
                buy_quantity: None,
                sell_quantity: None,
                levels: Levels::default(),
            })
        }),
        open_interest: None,
        buy_quantity: None,
        sell_quantity: None,
    }
}

/// A paper host whose policy names an options reference.
fn config(dir: &Path, nifty_options: bool) -> Config {
    let (mut c, mut cfg) = crate::runtime::decision::decision_fixture_config(dir);
    let private = |name: &str, body: &str| {
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        path
    };
    c.session = local(millis()).date_naive();
    c.previous_session = c.session.pred_opt().unwrap();
    c.execution.session_start_minute = 0;
    c.execution.session_end_minute = 1439;
    c.market_archive = Some(crate::runtime::MarketArchiveSettings {
        url: "postgresql://nivra@127.0.0.1:1/nivra_market".into(),
        password_file: private("archive.pw", "test-password\n"),
        retention: Default::default(),
    });
    c.dashboard_token_file = private("dash.token", "0123456789abcdef0123456789abcdef\n");
    let example: Value = serde_json::from_str(include_str!(
        "../../../../../../../packaging/rust/paper-current.example.json"
    ))
    .unwrap();
    c.paper_costs_by_segment =
        serde_json::from_value(example["paper_costs_by_segment"].clone()).unwrap();
    c.sleeves = crate::runtime::tests::test_sleeves("5000", "15000");
    c.capital = Some(a("20000"));
    c.nifty_options.enabled = nifty_options;
    cfg.strategy_execution = Some(planner::StrategyExecution {
        enabled: true,
        options_fallback: vec![
            "nifty_option_orb_vwap".into(),
            "nifty_option_momentum_pullback".into(),
        ],
        ..Default::default()
    });
    fs::write(
        c.planner_config.as_ref().unwrap(),
        serde_json::to_vec(&cfg).unwrap(),
    )
    .unwrap();
    c
}

#[test]
fn a_pushed_chain_receipt_calls_the_options_strategy_that_owns_the_sleeve() {
    let dir = tempfile::tempdir().unwrap();
    let c = config(dir.path(), true);
    let mut controller = Controller::start_for_test(&c).unwrap();
    let status = controller.option_strategy_status().unwrap();
    assert_eq!(status["enabled"], true);
    assert_eq!(status["coverage"]["reason"], "option_catalog_unavailable");

    // The chain the host prepares for today, with an expiry still ahead.
    let today = ExchangeDate::from_date(c.session).unwrap();
    let expiry = ExchangeDate::from_date(c.session + chrono::Days::new(4)).unwrap();
    let fixture = catalog("26000");
    let dated = nivra_core::market::OptionCatalog::try_new(
        today,
        fixture.underlying_key.clone(),
        fixture.underlying_symbol.clone(),
        expiry,
        fixture.spot,
        fixture.contracts.into_values().map(|mut contract| {
            contract.expiry = expiry;
            contract
        }),
    )
    .unwrap();
    controller.tradable = dated
        .contracts
        .values()
        .map(|contract| Instrument {
            key: contract.key.clone(),
            symbol: contract.symbol.clone(),
            series: "CE".into(),
            tick: contract.tick,
            etf: false,
        })
        .collect();
    controller.tradable_by_key = instrument_index(&controller.tradable);
    controller.p.options = Some(dated);

    let run = controller.option_strategy.as_mut().unwrap();
    run.settle_startup(&controller.db, &c, millis()).unwrap();
    let now = millis();
    controller
        .index_context
        .refresh(&c.nifty_options.underlying_key, &point("26010", None, now));
    let near = strategy_keys(&controller.p, &controller.index_context, &c);
    assert!(near.contains(&"NSE_FO|26000CE".to_owned()));
    // Nothing is called before a chain receipt arrives.
    controller.observe_options().unwrap();
    assert!(!controller.option_strategy.as_ref().unwrap().has_call());
    controller
        .commit_pushed_chain(BTreeMap::from([(
            "NSE_FO|26000CE".to_owned(),
            point("100", Some(("100", "100.20")), now),
        )]))
        .unwrap();
    controller.observe_options().unwrap();
    let run = controller.option_strategy.as_mut().unwrap();
    assert!(run.has_call());
    run.wait();
    controller.service_strategy_reply(millis(), false).unwrap();

    let options = controller.option_strategy_status().unwrap();
    assert_eq!(
        (&options["calls"], &options["failures"]),
        (&json!(1), &json!(0))
    );
    assert_eq!(options["latency"]["submit_to_reply"]["samples"], 1);
    assert_eq!(options["coverage"]["state"], "ready");
    assert_eq!(options["coverage"]["fresh_contracts"], 1);
    let rows = sleeves::rows(
        &controller.db,
        &controller.p,
        millis(),
        &json!({"enabled":true,"state":"blocked","options":options}),
        &json!({"enabled":false}),
        "waiting",
        None,
    )
    .unwrap();
    assert_eq!(rows[0]["entries"]["status"], "standing_down");
    let entries = &rows[1]["entries"];
    assert_eq!(rows[1]["sleeve"], "options");
    assert_eq!(entries["status"], "active");
    assert_eq!(
        entries["writers"][0],
        json!({"kind":"strategy_run","id":"fallback:nifty_option_orb_vwap",
            "basis":"fallback","version":"nifty_option_orb_vwap"})
    );
    controller.stop_archive().unwrap();
}

#[test]
fn the_options_executor_follows_the_lanes_choice_and_its_stand_down() {
    use crate::runtime::strategy_library::{Library, root};
    let dir = tempfile::tempdir().unwrap();
    let c = config(dir.path(), true);
    let mut controller = Controller::start_for_test(&c).unwrap();
    let cfg = controller.event_config.as_ref().unwrap();
    let policy = cfg.sleeve_policy(Sleeve::Options).unwrap();
    let library = Library::at(root(&c).unwrap());
    let (orb, pullback) = (
        "fallback:nifty_option_orb_vwap",
        "fallback:nifty_option_momentum_pullback",
    );
    let mut resolve = |choice: Option<Option<&str>>| {
        let now = millis();
        if let Some(id) = choice {
            library
                .select_by_lane(id, &policy, "regime", None, now)
                .unwrap();
        }
        let run = controller.option_strategy.as_mut().unwrap();
        run.refresh_choice(&controller.db, &c, now, true).unwrap();
        let writer = nivra_store::sleeve_writer::read(&controller.db, Sleeve::Options)
            .unwrap()
            .and_then(|receipt| receipt.writer().map(str::to_owned));
        let status = controller.option_strategy_status().unwrap();
        (writer, status["reason"].clone(), status["failures"].clone())
    };
    let runs = |id: &str| (Some(id.to_owned()), json!("no_active_strategy"), json!(0));
    assert_eq!(resolve(None), runs(orb));
    assert_eq!(resolve(Some(Some(pullback))), runs(pullback));
    // A stand-down leaves the sleeve without an entry writer, and is no failure.
    assert_eq!(
        resolve(Some(None)),
        (None, json!("strategy_lane_stood_down"), json!(0))
    );
    assert_eq!(resolve(Some(Some(orb))), runs(orb));
    controller.stop_archive().unwrap();
}

#[test]
fn an_options_reference_waits_for_the_option_mandate() {
    let dir = tempfile::tempdir().unwrap();
    let c = config(dir.path(), false);
    let mut controller = Controller::start_for_test(&c).unwrap();
    assert!(controller.option_strategy.is_none());
    assert_eq!(
        controller.option_strategy_status().unwrap(),
        json!({"enabled":false,"reason":"nifty_options_disabled"})
    );
    controller.stop_archive().unwrap();
}
