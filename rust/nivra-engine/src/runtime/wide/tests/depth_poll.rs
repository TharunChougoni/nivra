use super::super::tape::TapeWatch;
use super::*;
use crate::runtime::market_feed::{self, Point};
use nivra_core::intraday::{Clock, Features, Receipt};

/// One pushed Full frame's depth, exactly as the socket decodes it: a
/// two-sided touch on the frame's own clocks.
fn pushed_touch(source: i64, receipt: i64) -> Point {
    let quote = Quote {
        bid: Price::try_from(Amount::from_integer(100)).unwrap(),
        ask: Price::try_from(Amount::from_integer(101)).unwrap(),
        bid_units: 5_000,
        deeper_bids: Vec::new(),
        ask_units: 4_000,
        source,
        receipt,
    };
    Point {
        price: quote.ask,
        source,
        receipt,
        sequence: 7,
        last_trade: quote.source,
        prior_close: None,
        depth: Some(Features::reduce(Receipt {
            clock: Clock {
                source,
                receipt,
                sequence: 7,
            },
            vwap: None,
            volume: None,
            buy_quantity: None,
            sell_quantity: None,
            touch: Some(quote),
            levels: Default::default(),
        })),
        open_interest: None,
        buy_quantity: None,
        sell_quantity: None,
    }
}

#[test]
fn a_promoted_key_reads_depth_from_the_pushed_frame_and_skips_the_rest_poll() {
    let instrument = instrument(1);
    let key = instrument.key.clone();
    let mut scan = Scanner::default();
    let sample = scan.samples.entry(key.clone()).or_default();
    assert!(market_feed::observe_depth(sample, &instrument, &pushed_touch(1_000, 1_001)).unwrap());
    // The pushed frame is the depth source: the touch keeps the frame's own
    // source and receipt clocks, and no REST read restamps them.
    let pushed = scan.samples[&key].executable.clone().unwrap();
    assert_eq!((pushed.source, pushed.receipt), (1_000, 1_001));
    assert_eq!((pushed.bid_units, pushed.ask_units), (5_000, 4_000));
    assert!(crate::runtime::strategy::selection::executable(&scan, &key, 1_001).is_some());

    // A promoted key is not scheduled for the REST depth read, and takes no
    // room in it: the socket carries it.
    let tape = TapeWatch::default();
    let carried = BTreeSet::from([key.clone()]);
    let (keys, dropped) = tape.batch(&[&key], &BTreeSet::new(), &carried, 200);
    assert_eq!(keys, Vec::<&str>::new());
    assert_eq!(dropped, 0);

    // A name the socket does not carry keeps the read: the unstreamed tail.
    let (keys, dropped) = tape.batch(&[&key], &BTreeSet::new(), &BTreeSet::new(), 200);
    assert_eq!((keys, dropped), (vec![key.as_str()], 0));

    // In the controller, a promoted key carried on live socket B is skipped
    // by the REST depth poll, while an unstreamed tape tail or a down socket
    // keeps the 8 s read.
    let d = tempfile::tempdir().unwrap();
    let (mut c, _) = super::super::super::decision::decision_fixture_config(d.path());
    let archive_pw = d.path().join("archive.pw");
    fs::write(&archive_pw, "test-password\n").unwrap();
    fs::set_permissions(
        &archive_pw,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();
    c.market_archive = Some(crate::runtime::MarketArchiveSettings {
        url: "postgresql://nivra@127.0.0.1:1/nivra_market".into(),
        password_file: archive_pw,
        retention: Default::default(),
    });
    let token_path = d.path().join("dash.token");
    fs::write(&token_path, "0123456789abcdef0123456789abcdef\n").unwrap();
    fs::set_permissions(
        &token_path,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();
    c.dashboard_token_file = token_path;
    let mut controller = super::super::controller::Controller::start_for_test(&c).unwrap();
    let tail_inst = super::instrument(2);
    let tail_key = tail_inst.key.clone();
    let now = 2_000;
    controller.depth_candidates = vec![(key.clone(), Some(20.0))];
    controller.reconcile_strategy_inputs(now, true).unwrap();
    controller.tape.observe(
        now,
        &[super::super::super::agent::Ranked {
            instrument_key: tail_key.clone(),
            score: 10.0,
        }],
        1,
    );
    let feed_settings = market_feed::Settings {
        mode: market_feed::Mode::Ltpc,
        depth_mode: "full".into(),
        max_connections: 2,
        ..market_feed::Settings::default()
    };

    controller.feed_full_live = true;
    controller.feed_carried = BTreeSet::from([key.clone(), tail_key.clone()]);
    assert!(!controller.depth_rest_wanted());
    assert_eq!(
        controller.rest_depth_keys(&feed_settings),
        (Vec::<&str>::new(), 0)
    );
    assert_eq!(
        controller.depth_health(&feed_settings),
        serde_json::json!({
            "source": "pushed",
            "reason": null,
            "carried_keys": 2,
            "rest_keys": 0,
            "dropped_keys": 0,
            "rest_poll_ms": 8000,
            "rest_reads_per_min": 0.0,
        })
    );

    // Unstreamed tail: only the uncovered tape key uses REST.
    controller.feed_carried = BTreeSet::from([key.clone()]);
    assert!(controller.depth_rest_wanted());
    assert_eq!(
        controller.rest_depth_keys(&feed_settings),
        (vec![tail_key.as_str()], 0)
    );
    assert_eq!(
        controller.depth_health(&feed_settings),
        serde_json::json!({
            "source": "mixed",
            "reason": "unstreamed_tail",
            "carried_keys": 1,
            "rest_keys": 1,
            "dropped_keys": 0,
            "rest_poll_ms": 8000,
            "rest_reads_per_min": 7.5,
        })
    );

    // Socket B down: every promoted key returns to the 8 s REST depth poll.
    controller.feed_full_live = false;
    controller.feed_carried.clear();
    assert!(controller.depth_rest_wanted());
    assert_eq!(
        controller.rest_depth_keys(&feed_settings),
        (vec![key.as_str(), tail_key.as_str()], 0)
    );
    assert_eq!(
        controller.depth_health(&feed_settings),
        serde_json::json!({
            "source": "rest",
            "reason": "feed_full_down",
            "carried_keys": 0,
            "rest_keys": 2,
            "dropped_keys": 0,
            "rest_poll_ms": 8000,
            "rest_reads_per_min": 7.5,
        })
    );
}
