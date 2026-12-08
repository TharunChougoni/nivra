use super::*;
use cache::Socket;
use nivra_core::finance::Price;
use prost::Message;
use std::collections::VecDeque;
use wire::{Feed, FeedKind, Ltpc, Response, tests::option_frame};
struct Mock {
    revision: String,
    polls: VecDeque<std::result::Result<Poll, &'static str>>,
    subscriptions: Vec<Vec<String>>,
    changes: Vec<(String, String, Vec<String>)>,
    active: bool,
}
impl Transport for Mock {
    fn revision(&self) -> std::result::Result<String, &'static str> {
        Ok(self.revision.clone())
    }
    fn connect(&mut self, _mode: &str, keys: &[String]) -> std::result::Result<(), &'static str> {
        assert!(
            !self.active,
            "never open a second connection before closing the first"
        );
        self.active = true;
        self.subscriptions.push(keys.to_vec());
        Ok(())
    }
    fn subscription(
        &mut self,
        method: &str,
        mode: &str,
        keys: &[String],
    ) -> std::result::Result<(), &'static str> {
        assert!(self.active);
        self.changes
            .push((method.into(), mode.into(), keys.to_vec()));
        Ok(())
    }
    fn poll(&mut self) -> std::result::Result<Poll, &'static str> {
        self.polls.pop_front().unwrap_or(Ok(Poll::Idle))
    }
    fn close(&mut self) {
        self.active = false;
    }
}
fn frame(source: i64, price: f64) -> Vec<u8> {
    Response {
        kind: 1,
        current_ts: source,
        feeds: BTreeMap::from([(
            "NSE_EQ|A".into(),
            Feed {
                kind: Some(FeedKind::Ltpc(Ltpc {
                    ltp: price,
                    ltt: source,
                    ltq: 2,
                    cp: 100.0,
                })),
            },
        )]),
        market_info: None,
    }
    .encode_to_vec()
}
/// A provider market-info frame: the cash segment closed, and a code this
/// build cannot name for the derivatives segment.
fn status_frame(source: i64) -> Vec<u8> {
    Response {
        kind: 2,
        current_ts: source,
        feeds: BTreeMap::new(),
        market_info: Some(wire::MarketInfo {
            segment_status: BTreeMap::from([("NSE_EQ".into(), 3), ("NSE_FO".into(), 9)]),
        }),
    }
    .encode_to_vec()
}
mod load;

fn ltpc_link(keys: &[String], settings: &Settings, cache: &Arc<Mutex<Cache>>) -> Link {
    Link {
        mode: SocketMode::Ltpc,
        keys: keys.to_vec(),
        dynamic: None,
        current: BTreeSet::new(),
        archived: BTreeSet::new(),
        revision: None,
        token_checked: 0,
        retry_ms: settings.reconnect_initial_ms,
        settings: settings.clone(),
        cache: cache.clone(),
    }
}

fn full_link(settings: &Settings, cache: &Arc<Mutex<Cache>>) -> (Link, Arc<Mutex<Wanted>>) {
    let wanted = Arc::new(Mutex::new(Wanted::default()));
    let link = Link {
        mode: SocketMode::Full,
        keys: Vec::new(),
        dynamic: Some(Dynamic {
            wanted: wanted.clone(),
            families: None,
            generation: None,
            selected_at: 0,
        }),
        current: BTreeSet::new(),
        archived: BTreeSet::new(),
        revision: None,
        token_checked: 0,
        retry_ms: settings.reconnect_initial_ms,
        settings: settings.clone(),
        cache: cache.clone(),
    };
    (link, wanted)
}

fn full_fixture() -> Vec<u8> {
    let hex = "080112610a084e53455f45517c41125512530a510a1709000000000000594010e307180521000000000080584012180a16080b11cdccccccccfc58401807213333333333035940290000000000e05840309875490000000000c0724051000000000000594018e807";
    (0..hex.len())
        .step_by(2)
        .map(|n| u8::from_str_radix(&hex[n..n + 2], 16).unwrap())
        .collect()
}

#[test]
fn provider_depth_frame_decodes_touch_and_features() {
    let allowed = BTreeSet::from(["NSE_EQ|A".into()]);
    for (index, hex) in [
            "080112610a084e53455f45517c41125512530a510a1709000000000000594010e307180521000000000080584012180a16080b11cdccccccccfc58401807213333333333035940290000000000e05840309875490000000000c0724051000000000000594018e807",
            "080112420a084e53455f45517c4112361a340a1709000000000000594010e30718052100000000008058401216080b11cdccccccccfc5840180721333333333303594020987518e807",
        ].into_iter().enumerate() {
            let bytes: Vec<_> = (0..hex.len())
                .step_by(2)
                .map(|n| u8::from_str_radix(&hex[n..n + 2], 16).unwrap())
                .collect();
            let points = decode(&bytes, 1001, 0, &allowed).unwrap().points;
            assert_eq!(
                points.get("NSE_EQ|A").map(|point| point.price),
                Some(Price::parse("100").unwrap()),
            );
            let point = &points["NSE_EQ|A"];
            assert_eq!(point.last_trade, 995);
            let data = point.depth.as_ref().unwrap();
            assert_eq!((data.clock.source, data.clock.receipt), (1000, 1001));
            assert_eq!(data.volume, Some(15_000));
            assert_eq!(
                data.vwap.map(|vwap| vwap.amount().to_f64()),
                (index == 0).then_some(99.5)
            );
            assert_eq!(data.imbalance, (index == 0).then_some(0.75));
            let quote = data.touch.as_ref().unwrap();
            assert_eq!((quote.bid_units, quote.ask_units), (11, 7));
            assert_eq!(quote.bid, Price::parse("99.95").unwrap());
            assert_eq!(quote.ask, Price::parse("100.05").unwrap());
        }
}
#[test]
fn full_socket_replays_the_current_demand_after_reconnect_and_leaves_ltpc_alone() {
    let keys = ["NSE_EQ|A".to_owned(), "NSE_EQ|B".to_owned()];
    let settings = Settings {
        mode: Mode::Ltpc,
        depth_mode: "full".into(),
        max_connections: 2,
        reconnect_initial_ms: 100,
        ..Settings::default()
    };
    settings.validate().unwrap();
    let cache = Arc::new(Mutex::new(Cache {
        ltpc: Socket {
            connected: true,
            last_activity: Some(1000),
            ..Socket::default()
        },
        ..Cache::default()
    }));
    let (mut controller, wanted) = full_link(&settings, &cache);
    let demand = |key: &str| FullDemand {
        held: BTreeSet::from([key.to_owned()]),
        ..FullDemand::default()
    };
    *wanted.lock().unwrap() = Wanted {
        demand: demand(&keys[0]),
        generation: 1,
    };
    let mut transport = Mock {
        revision: "fixture".into(),
        polls: VecDeque::new(),
        subscriptions: vec![],
        changes: vec![],
        active: false,
    };
    controller.step(&mut transport, 1000);
    let command =
        |method: &str, key: &str| (method.to_owned(), "full".to_owned(), vec![key.to_owned()]);
    assert_eq!(transport.subscriptions, [Vec::<String>::new()]);
    assert_eq!(transport.changes, [command("sub", &keys[0])]);
    assert_eq!(cache.lock().unwrap().full.subscribed(), 1);
    // An unchanged demand sends nothing.
    transport.changes.clear();
    controller.step(&mut transport, 1001);
    assert!(transport.changes.is_empty());

    *wanted.lock().unwrap() = Wanted {
        demand: demand(&keys[1]),
        generation: 2,
    };
    transport.polls.push_back(Err("feed_closed"));
    controller.step(&mut transport, 1100);
    assert!(!transport.active);
    assert_eq!(
        transport.changes,
        [command("unsub", &keys[0]), command("sub", &keys[1])]
    );
    {
        let c = cache.lock().unwrap();
        assert_eq!(c.full.subscribed(), 0);
        assert_eq!(c.full.reconnects, 1);
        assert!(c.depth_updates.reconnected);
        // A Full socket failure leaves the LTPC socket's state alone.
        assert!(c.ltpc.connected);
        assert_eq!(c.ltpc.reconnects, 0);
    }

    transport.changes.clear();
    controller.step(&mut transport, 1200);
    assert_eq!(transport.subscriptions.len(), 2);
    assert_eq!(transport.changes, [command("sub", &keys[1])]);
}

#[test]
fn full_socket_ignores_previous_keys_after_reconnecting_without_demand() {
    let key = "NSE_EQ|A";
    let settings = Settings {
        reconnect_initial_ms: 100,
        ..Settings::default()
    };
    let cache = Arc::new(Mutex::new(Cache::default()));
    let (mut link, wanted) = full_link(&settings, &cache);
    *wanted.lock().unwrap() = Wanted {
        demand: FullDemand {
            held: BTreeSet::from([key.to_owned()]),
            ..FullDemand::default()
        },
        generation: 1,
    };
    let mut transport = Mock {
        revision: "fixture".into(),
        polls: VecDeque::new(),
        subscriptions: vec![],
        changes: vec![],
        active: false,
    };
    link.step(&mut transport, 1000);
    assert_eq!(cache.lock().unwrap().full.subscribed(), 1);

    transport.polls.push_back(Err("feed_closed"));
    link.step(&mut transport, 1100);
    *wanted.lock().unwrap() = Wanted {
        demand: FullDemand::default(),
        generation: 2,
    };

    transport
        .polls
        .push_back(Ok(Poll::Data(frame(1200, 100.0), 1200)));
    link.step(&mut transport, 1200);
    let cache = cache.lock().unwrap();
    assert!(cache.full.connected);
    assert_eq!(cache.full.subscribed(), 0);
    assert!(!cache.full.points.contains_key(key));
}

#[test]
fn mock_v3_feed_decoding_reconnect_rotation_staleness_and_fallback() {
    let first = ConnectionPermit::acquire(2).unwrap();
    let second = ConnectionPermit::acquire(2).unwrap();
    assert!(ConnectionPermit::acquire(2).is_err());
    drop((first, second));
    let keys = vec!["NSE_EQ|A".to_owned()];
    let allowed = keys.iter().cloned().collect();
    // Independent provider-wire fixture (not a round-trip of our decoder).
    let hex =
        "080112250a084e53455f45517c4112190a1709000000000000594010e807180521000000000000594018e807";
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|n| u8::from_str_radix(&hex[n..n + 2], 16).unwrap())
        .collect::<Vec<_>>();
    let points = decode(&bytes, 1001, 0, &allowed).unwrap().points;
    assert_eq!(points[&keys[0]].price, Price::parse("100").unwrap());
    assert_eq!(
        (points[&keys[0]].source, points[&keys[0]].receipt),
        (1000, 1001)
    );
    assert!(decode(&bytes, 999, 0, &allowed).is_err());
    assert!(decode(&[0xff], 1001, 0, &allowed).is_err());
    assert!(
        decode(&bytes, 1001, 0, &BTreeSet::new())
            .unwrap()
            .points
            .is_empty()
    );
    // Configured NSE_INDEX keys join the same subscription list; disabled
    // feeds add nothing and a duplicate key is refused, not folded.
    let index_key = "NSE_INDEX|Nifty 50".to_owned();
    let universe = vec![Instrument {
        etf: false,
        key: keys[0].clone(),
        symbol: "A".into(),
        series: "EQ".into(),
        tick: Price::parse("0.05").unwrap(),
    }];
    let mut c = super::super::tests::config(Path::new("fixture"));
    let settings_for_keys = Settings::default();
    assert_eq!(
        subscription_keys(&c, &universe, &settings_for_keys).unwrap(),
        keys
    );
    c.index_feeds.enabled = true;
    c.quote_keys.prefixes.push("NSE_INDEX|".into());
    c.validate().unwrap();
    let subscribed = subscription_keys(&c, &universe, &settings_for_keys).unwrap();
    assert_eq!(subscribed.len(), keys.len() + 3);
    assert_eq!(&subscribed[keys.len()..], c.index_feeds.keys.as_slice());
    assert!(subscription_keys(&c, &[], &settings_for_keys).is_err());
    let mut duplicate = c.clone();
    duplicate.index_feeds.keys = vec![keys[0].clone()];
    assert!(subscription_keys(&duplicate, &universe, &settings_for_keys).is_err());
    // Index prices decode only for the configured allowlist; the LTPC point
    // keeps its prior close for read-only context.
    let index_frame = Response {
        kind: 1,
        current_ts: 1000,
        feeds: BTreeMap::from([(
            index_key.clone(),
            Feed {
                kind: Some(FeedKind::Ltpc(Ltpc {
                    ltp: 24_500.0,
                    ltt: 1000,
                    ltq: 0,
                    cp: 24_400.0,
                })),
            },
        )]),
        market_info: None,
    }
    .encode_to_vec();
    let index_allowed = BTreeSet::from([index_key.clone()]);
    let index_points = decode(&index_frame, 1001, 0, &index_allowed)
        .unwrap()
        .points;
    assert_eq!(
        index_points[&index_key].price,
        Price::parse("24500").unwrap()
    );
    assert_eq!(
        index_points[&index_key].prior_close,
        Some(Price::parse("24400").unwrap())
    );
    assert!(
        decode(&index_frame, 1001, 0, &allowed)
            .unwrap()
            .points
            .is_empty(),
        "cash subscription must not accept index keys"
    );
    let settings = Settings {
        tick_ms: 100,
        stale_age_ms: 500,
        metadata_poll_ms: 100,
        metadata_stale_ms: 500,
        reconnect_initial_ms: 100,
        reconnect_max_ms: 400,
        token_check_ms: 100,
        heartbeat_timeout_ms: 1000,
        scan_activity_timeout_ms: 500,
        source_clock_skew_ms: 0,
        ..Settings::default()
    };
    settings.validate().unwrap();
    // One walk of a 2,779-name universe in 500-key reads ends within half of
    // the metadata staleness, never faster than one read per poll interval.
    let walk = Settings::default();
    assert_eq!(walk.metadata_walk_ms(2_779, 500), 25_000);
    assert_eq!(walk.metadata_walk_ms(100_000, 500), walk.metadata_poll_ms);
    let cache = Arc::new(Mutex::new(Cache::default()));
    let mut controller = ltpc_link(&keys, &settings, &cache);
    let mut mock = Mock {
        revision: "day-one".into(),
        polls: VecDeque::from([Ok(Poll::Data(bytes, 1001))]),
        subscriptions: vec![],
        changes: Vec::new(),
        active: false,
    };
    controller.step(&mut mock, 1001);
    assert!(!cache.lock().unwrap().fallback(1001, &settings));
    assert_eq!(
        cache.lock().unwrap().health(1001, &settings)["ticks_total"],
        1
    );
    controller.ingest(&mut mock, &frame(1100, 101.0), 1100);
    // Invalid and delayed points must not inflate accepted tick telemetry.
    controller.ingest(&mut mock, &frame(1100, 0.0), 1100);
    controller.ingest(&mut mock, &frame(1000, 100.0), 1100);
    let health = cache.lock().unwrap().health(1100, &settings);
    assert_eq!(health["ticks_total"], 2);
    assert_eq!(health["tick_rate_per_s"], 2.0 / 60.0);
    assert_eq!(
        cache.lock().unwrap().health(61001, &settings)["tick_rate_per_s"],
        1.0 / 60.0
    );
    assert_eq!(
        cache.lock().unwrap().health(61100, &settings)["tick_rate_per_s"],
        0.0
    );
    // Index-only points never mask a missing cash screening price.
    let mut index_only = Cache {
        screening_keys: BTreeSet::from([keys[0].clone()]),
        ltpc: Socket {
            connected: true,
            last_activity: Some(1001),
            ..Socket::default()
        },
        ..Cache::default()
    };
    index_only.ltpc.points.insert(
        index_key.clone(),
        Point {
            price: Price::parse("24500").unwrap(),
            source: 1000,
            receipt: 1001,
            sequence: 0,
            last_trade: 1000,
            prior_close: None,
            depth: None,
            open_interest: None,
            buy_quantity: None,
            sell_quantity: None,
        },
    );
    assert!(index_only.fallback(1001, &settings));
    index_only.ltpc.points.insert(
        keys[0].clone(),
        Point {
            price: Price::parse("100").unwrap(),
            source: 1000,
            receipt: 1001,
            sequence: 0,
            last_trade: 1000,
            prior_close: None,
            depth: None,
            open_interest: None,
            buy_quantity: None,
            sell_quantity: None,
        },
    );
    assert!(!index_only.fallback(1001, &settings));

    mock.polls.push_back(Err("feed_closed"));
    controller.step(&mut mock, 1101);
    assert_eq!(
        cache.lock().unwrap().health(1101, &settings)["reconnects"],
        1
    );
    assert!(cache.lock().unwrap().fallback(1101, &settings));
    controller.step(&mut mock, 1200);
    assert_eq!(mock.subscriptions.len(), 1);
    controller.step(&mut mock, 1201);
    assert_eq!(mock.subscriptions.len(), 2);
    assert!(
        cache.lock().unwrap().ltpc.points.is_empty(),
        "reconnect waits for a new snapshot"
    );
    mock.polls
        .push_back(Ok(Poll::Data(frame(1202, 101.0), 1203)));
    controller.step(&mut mock, 1203);
    assert!(!cache.lock().unwrap().fallback(1203, &settings));
    // Daily application-token renewal reauthorizes/resubscribes the same universe.
    mock.revision = "day-two".into();
    controller.step(&mut mock, 1304);
    assert_eq!(mock.subscriptions.len(), 3);
    assert!(mock.subscriptions.iter().all(|sub| sub == &keys));
    assert!(cache.lock().unwrap().fallback(1304, &settings));
    mock.polls
        .push_back(Ok(Poll::Data(frame(1400, 102.0), 1401)));
    controller.step(&mut mock, 1401);
    let instrument = Instrument {
        etf: false,
        key: keys[0].clone(),
        symbol: "A".into(),
        series: "EQ".into(),
        tick: Price::parse("0.05").unwrap(),
    };
    let mut scan = Scanner {
        screens: Some(nivra_core::execution::ScreenPolicy::recommended()),
        ..Scanner::default()
    };
    let sample = scan.samples.entry(keys[0].clone()).or_default();
    sample.market_fields = Some(nivra_core::execution::MarketFields {
        session_vwap: None,
        best_bid: None,
        best_bid_qty: None,
        best_ask: None,
        best_ask_qty: None,
        total_buy_quantity: None,
        total_sell_quantity: None,
        lower_circuit_limit: nivra_core::execution::a("80"),
        upper_circuit_limit: nivra_core::execution::a("120"),
        volume: 20000,
    });
    sample.market_fields_receipt = Some(1000);
    let points = cache.lock().unwrap().ltpc.points.clone();
    observe_cache(
        &mut scan,
        std::slice::from_ref(&instrument),
        &points,
        &settings,
        1402,
        Some(1401),
        None,
    )
    .unwrap();
    assert_eq!(scan.samples[&keys[0]].reason, "eligible_no_signal");
    assert_eq!(scan.samples[&keys[0]].market_fields_receipt, Some(1000));
    observe_cache(
        &mut scan,
        std::slice::from_ref(&instrument),
        &points,
        &settings,
        1902,
        Some(1401),
        None,
    )
    .unwrap();
    assert_eq!(scan.samples[&keys[0]].reason, "stale");
    assert_eq!(
        scan.samples[&keys[0]].seen, 1401,
        "clock samples never renew quote receipt"
    );
    mock.polls
        .push_back(Ok(Poll::Data(frame(1950, 103.0), 1951)));
    controller.step(&mut mock, 1951);
    observe_cache(
        &mut scan,
        std::slice::from_ref(&instrument),
        &cache.lock().unwrap().ltpc.points,
        &settings,
        1952,
        Some(1951),
        None,
    )
    .unwrap();
    assert_eq!(
        scan.samples[&keys[0]].reason, "missing_market_fields",
        "LTPC cannot renew volume/band metadata"
    );
    assert!(cache.lock().unwrap().fallback(2452, &settings));
    assert_eq!(
        cache.lock().unwrap().health(2452, &settings)["reason"],
        "feed_stale_or_no_ltpc"
    );
    // Heartbeats keep the transport alive but do not refresh price timestamps.
    mock.polls.push_back(Ok(Poll::Heartbeat));
    controller.step(&mut mock, 2452);
    assert!(!cache.lock().unwrap().fallback(2452, &settings));
    controller.step(&mut mock, 3453);
    assert_eq!(
        cache.lock().unwrap().ltpc.last_error,
        Some("feed_heartbeat_timeout")
    );
    let retry = cache.lock().unwrap().ltpc.next_retry;
    mock.polls.push_back(Err("feed_read_failed"));
    controller.step(&mut mock, retry);
    assert_eq!(
        controller.retry_ms, 400,
        "bounded exponential reconnect backoff"
    );
    assert!(cache.lock().unwrap().fallback(retry, &settings));
    assert!(!mock.active);
    // A connection that held for the backoff ceiling was healthy without a
    // tick, so its clean drop reconnects after the initial delay again.
    let reconnect = cache.lock().unwrap().ltpc.next_retry;
    mock.polls.push_back(Ok(Poll::Heartbeat));
    controller.step(&mut mock, reconnect);
    assert!(mock.active);
    mock.polls.push_back(Ok(Poll::Heartbeat));
    controller.step(&mut mock, reconnect + 300);
    mock.polls.push_back(Err("feed_read_failed"));
    controller.step(&mut mock, reconnect + 400);
    assert_eq!(cache.lock().unwrap().ltpc.next_retry, reconnect + 500);
    assert_eq!(controller.retry_ms, 200);
    assert!(
        Settings {
            max_connections: 3,
            ..settings
        }
        .validate()
        .is_err()
    );
}

#[test]
fn transport_settings_preserve_defaults_and_reject_invalid_bounds() {
    let settings: Settings = serde_json::from_value(json!({})).unwrap();
    assert_eq!(settings.max_connect_addresses, 2);
    assert_eq!(settings.connect_timeout_ms, 3000);
    assert_eq!(settings.handshake_io_timeout_ms, 3000);
    assert_eq!(settings.read_poll_timeout_ms, 250);
    assert_eq!(settings.worker_idle_sleep_ms, 25);
    settings.validate().unwrap();
    let defaults = serde_json::to_value(&settings).unwrap();
    for (field, maximum) in [
        ("max_connect_addresses", 64),
        ("connect_timeout_ms", 86_400_000),
        ("handshake_io_timeout_ms", 86_400_000),
        ("read_poll_timeout_ms", 86_400_000),
        ("worker_idle_sleep_ms", 86_400_000),
    ] {
        for value in [0, maximum + 1] {
            let mut config = defaults.clone();
            config[field] = json!(value);
            let invalid: Settings = serde_json::from_value(config).unwrap();
            assert!(invalid.validate().is_err(), "{field}={value}");
        }
        for value in [1, maximum] {
            let mut config = defaults.clone();
            config[field] = json!(value);
            let valid: Settings = serde_json::from_value(config).unwrap();
            assert!(valid.validate().is_ok(), "{field}={value}");
        }
    }
}

#[test]
fn fresh_drop_fraction_defaults_and_bounds() {
    let settings: Settings = serde_json::from_value(json!({})).unwrap();
    assert_eq!(settings.fresh_drop_alert_fraction, 0.5);
    for fraction in [0.0, -0.1, 1.01, f64::NAN, f64::INFINITY] {
        assert!(
            Settings {
                fresh_drop_alert_fraction: fraction,
                ..settings.clone()
            }
            .validate()
            .is_err()
        );
    }
    for fraction in [0.01, 0.5, 1.0] {
        assert!(
            Settings {
                fresh_drop_alert_fraction: fraction,
                ..settings.clone()
            }
            .validate()
            .is_ok()
        );
    }
}

#[test]
fn quiet_prices_follow_connection_liveness_without_renewing_financial_receipts() {
    let settings: Settings = serde_json::from_value(json!({})).unwrap();
    assert_eq!(settings.scan_activity_timeout_ms, 30_000);
    assert_eq!(settings.telemetry_window_ms, 60_000);
    for window in [0, 99, 86_400_001] {
        assert!(
            Settings {
                telemetry_window_ms: window,
                ..settings.clone()
            }
            .validate()
            .is_err()
        );
    }
    for timeout in [0, 99, 86_400_001] {
        assert!(
            Settings {
                scan_activity_timeout_ms: timeout,
                ..settings.clone()
            }
            .validate()
            .is_err()
        );
    }
    let key = "NSE_EQ|A".to_owned();
    let instrument = Instrument {
        etf: false,
        key: key.clone(),
        symbol: "A".into(),
        series: "EQ".into(),
        tick: Price::parse("0.05").unwrap(),
    };
    let cache = Arc::new(Mutex::new(Cache::default()));
    let mut controller = ltpc_link(std::slice::from_ref(&key), &settings, &cache);
    let mut mock = Mock {
        revision: "fixture".into(),
        polls: VecDeque::from([Ok(Poll::Heartbeat)]),
        subscriptions: vec![],
        changes: Vec::new(),
        active: false,
    };
    controller.step(&mut mock, 1000);
    assert!(
        cache.lock().unwrap().fallback(1000, &settings),
        "heartbeat alone supplies no valid price"
    );
    mock.polls
        .push_back(Ok(Poll::Data(frame(1001, 100.0), 1001)));
    controller.step(&mut mock, 1001);
    mock.polls.push_back(Ok(Poll::Heartbeat));
    controller.step(&mut mock, 25_000);
    let mut scan = Scanner::default();
    let sample = scan.samples.entry(key.clone()).or_default();
    sample.market_fields = Some(nivra_core::execution::MarketFields {
        session_vwap: None,
        best_bid: None,
        best_bid_qty: None,
        best_ask: None,
        best_ask_qty: None,
        total_buy_quantity: None,
        total_sell_quantity: None,
        lower_circuit_limit: nivra_core::execution::a("80"),
        upper_circuit_limit: nivra_core::execution::a("120"),
        volume: 20_000,
    });
    sample.market_fields_receipt = Some(1000);
    let c = cache.lock().unwrap();
    assert!(!c.fallback(55_000, &settings));
    assert!(c.fallback(55_001, &settings));
    observe_cache(
        &mut scan,
        std::slice::from_ref(&instrument),
        &c.ltpc.points,
        &settings,
        25_000,
        c.ltpc.last_activity,
        None,
    )
    .unwrap();
    assert_eq!(scan.samples[&key].seen, 1001);
    assert_eq!(scan.samples[&key].source, Some(1001));
    assert!(scan.samples[&key].executable.is_none());
    let discovery: super::super::discovery::Settings = serde_json::from_value(json!({
        "max_scan_age_ms": 2000, "max_prospects": 10, "market_feed": { "mode": "ltpc" }
    }))
    .unwrap();
    for now in [25_000, 55_000] {
        let projection = super::super::discovery::project(
            &scan,
            std::slice::from_ref(&instrument),
            &discovery,
            now,
        );
        assert_eq!(projection["fresh_count"], 1);
        assert_eq!(projection["eligible_count"], 1);
        assert_eq!(
            nivra_core::strategy::extract_features(&scan, now, 2000)
                .rows
                .len(),
            1
        );
    }
    let projection = super::super::discovery::project(
        &scan,
        std::slice::from_ref(&instrument),
        &discovery,
        55_001,
    );
    assert_eq!(projection["fresh_count"], 0);
    drop(c);
    controller.step(&mut mock, 55_001);
    assert!(!cache.lock().unwrap().ltpc.connected);
    let retry = cache.lock().unwrap().ltpc.next_retry;
    mock.polls.push_back(Ok(Poll::Heartbeat));
    controller.step(&mut mock, retry);
    let c = cache.lock().unwrap();
    assert!(
        c.ltpc.points.is_empty(),
        "new connection requires its own price"
    );
    assert!(c.fallback(retry, &settings));
    observe_cache(
        &mut scan,
        std::slice::from_ref(&instrument),
        &c.ltpc.points,
        &settings,
        retry,
        c.ltpc.last_activity,
        None,
    )
    .unwrap();
    // The old stream price no longer counts; the metadata walk prices the name.
    assert!(scan.samples[&key].scan_activity.is_none());
    let projection = super::super::discovery::project(
        &scan,
        std::slice::from_ref(&instrument),
        &discovery,
        retry,
    );
    assert_eq!(projection["fresh_count"], 0);
}

fn two(source: i64, good: Ltpc, bad: Ltpc) -> Vec<u8> {
    Response {
        kind: 1,
        current_ts: source,
        feeds: BTreeMap::from([
            (
                "NSE_EQ|A".into(),
                Feed {
                    kind: Some(FeedKind::Ltpc(good)),
                },
            ),
            (
                "NSE_EQ|B".into(),
                Feed {
                    kind: Some(FeedKind::Ltpc(bad)),
                },
            ),
        ]),
        market_info: None,
    }
    .encode_to_vec()
}
fn ltpc(ltp: f64, ltt: i64) -> Ltpc {
    Ltpc {
        ltp,
        ltt,
        ltq: 1,
        cp: 100.0,
    }
}
#[test]
fn one_invalid_instrument_or_small_clock_skew_never_drops_the_frame() {
    let allowed: BTreeSet<String> = ["NSE_EQ|A".into(), "NSE_EQ|B".into()].into();
    // Untraded at the open (ltp 0) or NaN: skip that key, keep the rest.
    for bad in [ltpc(0.0, 0), ltpc(f64::NAN, 900), ltpc(10.0, -1)] {
        let d = decode(&two(1000, ltpc(100.0, 990), bad), 1001, 0, &allowed).unwrap();
        assert_eq!((d.points.len(), d.invalid), (1, 1));
        assert!(d.points.contains_key("NSE_EQ|A"));
    }
    // Exchange/provider clocks a little ahead of ours are tolerated within config.
    let ahead = two(1500, ltpc(100.0, 1400), ltpc(101.0, 1500));
    assert!(decode(&ahead, 1001, 0, &allowed).is_err());
    let d = decode(&ahead, 1001, 500, &allowed).unwrap();
    assert_eq!((d.points.len(), d.invalid), (2, 0));
    assert_eq!(
        d.points["NSE_EQ|A"].source, 1001,
        "source never leads receipt"
    );
    assert!(decode(&ahead, 1001, 400, &allowed).is_err());
    assert!(
        Settings {
            source_clock_skew_ms: 5001,
            ..Settings::default()
        }
        .validate()
        .is_err()
    );
}
#[test]
fn invalid_opening_ticks_preserve_connection_but_cannot_hide_staleness() {
    let settings = Settings {
        stale_age_ms: 500,
        source_clock_skew_ms: 100,
        reconnect_initial_ms: 100,
        ..Settings::default()
    };
    settings.validate().unwrap();
    let keys = vec!["NSE_EQ|A".into(), "NSE_EQ|B".into()];
    let cache = Arc::new(Mutex::new(Cache::default()));
    let mut controller = ltpc_link(&keys, &settings, &cache);
    let mut mock = Mock {
        revision: "fixture".into(),
        polls: VecDeque::new(),
        subscriptions: vec![],
        changes: Vec::new(),
        active: false,
    };
    // A valid key at the exact configured skew boundary survives an invalid peer.
    mock.polls.push_back(Ok(Poll::Data(
        two(1100, ltpc(100.0, 1100), ltpc(0.0, 0)),
        1000,
    )));
    controller.step(&mut mock, 1000);
    {
        let c = cache.lock().unwrap();
        assert!(!c.fallback(1000, &settings));
        assert_eq!(c.ltpc.invalid, 1);
        assert_eq!(
            (
                c.ltpc.points[&keys[0]].source,
                c.ltpc.points[&keys[0]].receipt
            ),
            (1000, 1000)
        );
    }
    // All-invalid frames are transport activity, never new price evidence.
    mock.polls.push_back(Ok(Poll::Data(
        two(1500, ltpc(0.0, 0), ltpc(101.0, 1601)),
        1500,
    )));
    controller.step(&mut mock, 1500);
    {
        let c = cache.lock().unwrap();
        assert!(!c.fallback(1500, &settings));
        assert!(!c.fallback(1501, &settings));
        assert_eq!(c.ltpc.invalid, 3);
        assert_eq!(c.ltpc.last_activity, Some(1500));
        assert_eq!(c.ltpc.last_tick, Some(1000));
        assert_eq!(c.ltpc.points[&keys[0]].receipt, 1000);
        assert_eq!(c.ltpc.reconnects, 0);
    }
    assert!(mock.active);
    assert_eq!(mock.subscriptions.len(), 1);
    // A delayed frame keeps transport alive but cannot replace retained price evidence.
    mock.polls.push_back(Ok(Poll::Data(frame(999, 99.0), 1600)));
    controller.step(&mut mock, 1600);
    assert!(!cache.lock().unwrap().fallback(1600, &settings));
    assert_eq!(cache.lock().unwrap().ltpc.points[&keys[0]].receipt, 1000);
    mock.polls
        .push_back(Ok(Poll::Data(frame(1700, 102.0), 1700)));
    controller.step(&mut mock, 1700);
    assert!(!cache.lock().unwrap().fallback(1700, &settings));
    assert_eq!(mock.subscriptions.len(), 1, "recovery needs no reconnect");
    // Frame-wide invalid source time remains a real failure, beyond tolerance.
    mock.polls
        .push_back(Ok(Poll::Data(frame(1901, 103.0), 1800)));
    controller.step(&mut mock, 1800);
    {
        let c = cache.lock().unwrap();
        assert_eq!(c.ltpc.last_error, Some("feed_source_time_invalid"));
        assert!(c.fallback(1800, &settings));
        assert_eq!(c.ltpc.next_retry, 1900);
        assert_eq!(c.ltpc.points[&keys[0]].receipt, 1700);
    }
    assert!(!mock.active);
    controller.step(&mut mock, 1899);
    assert_eq!(mock.subscriptions.len(), 1);
    mock.polls
        .push_back(Ok(Poll::Data(frame(1900, 104.0), 1900)));
    controller.step(&mut mock, 1900);
    assert_eq!(mock.subscriptions, vec![keys.clone(), keys]);
    assert!(!cache.lock().unwrap().fallback(1900, &settings));
    assert_eq!(cache.lock().unwrap().ltpc.last_error, None);
}

fn worker(cache: Cache, settings: Settings) -> Worker {
    Worker {
        cache: Arc::new(Mutex::new(cache)),
        cancelled: Arc::new(AtomicBool::new(false)),
        handles: Vec::new(),
        wanted: None,
        universe: BTreeSet::new(),
        settings,
    }
}

#[test]
fn ticks_newer_than_a_stale_loop_clock_are_not_reported_as_fallback() {
    let settings = Settings::default();
    let cache = Cache {
        ltpc: Socket {
            connected: true,
            connected_since: Some(0),
            last_tick: Some(100_000),
            last_activity: Some(100_000),
            points: decode(
                &frame(100_000, 100.0),
                100_000,
                0,
                &BTreeSet::from(["NSE_EQ|A".into()]),
            )
            .unwrap()
            .points,
            ..Socket::default()
        },
        ..Cache::default()
    };
    // A loop-start clock sampled before the tick sees a negative age (the #34 flap).
    assert!(cache.fallback(99_000, &settings));
    // The worker snapshot reads its own clock, which is never behind its receipts.
    let Cache { ltpc, .. } = cache;
    let worker = worker(
        Cache {
            ltpc: Socket {
                last_tick: Some(millis()),
                last_activity: Some(millis()),
                ..ltpc
            },
            ..Cache::default()
        },
        settings,
    );
    let snapshot = worker.snapshot().unwrap();
    assert!(!snapshot.fallback);
    assert_eq!(snapshot.health["state"], "streaming");
    assert!(snapshot.now >= millis() - 1000);
}

#[test]
fn broad_prices_stay_in_the_cache_and_full_receipts_notify_the_book() {
    let inbox = super::super::controller_events::Inbox::new();
    let key = "NSE_EQ|A".to_string();
    let cache = Arc::new(Mutex::new(Cache {
        controller_notify: Some(inbox.notify()),
        strategy_keys: BTreeSet::from([key.clone()]),
        ..Cache::default()
    }));
    let settings = Settings::default();
    let (mut controller, _) = full_link(&settings, &cache);
    controller.current = BTreeSet::from([key.clone()]);
    cache.lock().unwrap().full.last_tick = Some(999);
    let mut mock = Mock {
        revision: "fixture".into(),
        polls: VecDeque::new(),
        subscriptions: Vec::new(),
        changes: Vec::new(),
        active: false,
    };
    controller.ingest(&mut mock, &frame(1_000, 100.0), 1_001);
    assert!(
        !inbox
            .wait(Duration::ZERO)
            .contains(super::super::controller_events::Event::Feed)
    );
    controller.ingest(&mut mock, &full_fixture(), 1_002);
    controller.ingest(&mut mock, &full_fixture(), 1_003);
    assert_eq!(
        controller.cache.lock().unwrap().depth_updates.prospects[&key].receipt,
        1_003
    );
    assert!(
        inbox
            .wait(Duration::ZERO)
            .contains(super::super::controller_events::Event::Feed)
    );
    controller.cache.lock().unwrap().held.insert(key);
    controller.ingest(&mut mock, &full_fixture(), 1_004);
    controller.ingest(&mut mock, &full_fixture(), 1_005);
    let cache = controller.cache.lock().unwrap();
    let held: Vec<_> = cache
        .depth_updates
        .held
        .iter()
        .map(|(_, point)| point.receipt)
        .collect();
    assert_eq!(held, [1_004, 1_005]);
}

#[test]
fn a_provider_status_frame_names_the_phase_and_never_the_exchange_calendar() {
    let settings = Settings::default();
    let cache = Arc::new(Mutex::new(Cache::default()));
    let (mut controller, _) = full_link(&settings, &cache);
    let mut mock = Mock {
        revision: "fixture".into(),
        polls: VecDeque::new(),
        subscriptions: Vec::new(),
        changes: Vec::new(),
        active: false,
    };
    // Before the provider says anything the feed reports no status rather than
    // guessing a phase from the clock.
    assert_eq!(
        cache.lock().unwrap().health(1_000, &settings)["market_status"]["state"],
        "not_reported"
    );
    controller.ingest(&mut mock, &status_frame(1_000), 1_001);
    let health = cache.lock().unwrap().health(1_500, &settings);
    assert_eq!(health["market_status"]["state"], "reported");
    assert_eq!(
        health["market_status"]["segments"]["NSE_EQ"],
        "normal_close"
    );
    assert_eq!(health["market_status"]["source_ms"], 1_000);
    assert_eq!(health["market_status"]["age_ms"], 499);
    assert_eq!(
        health["market_status"]["basis"],
        "provider_segment_status_never_exchange_calendar_evidence"
    );
    // A code this build cannot name is dropped, and a status frame is not a
    // price: nothing reaches the book's cached keys.
    assert!(health["market_status"]["segments"].get("NSE_FO").is_none());
    assert_eq!(health["cached_keys"], 0);
    // The claim belongs to the connection that reported it.
    controller.failure(&mut mock, 1_600, "feed_closed");
    assert_eq!(
        cache.lock().unwrap().health(1_600, &settings)["market_status"]["state"],
        "not_reported"
    );
}

#[test]
fn ltpc_socket_streams_every_cash_name_the_index_keys_and_family_spots() {
    let name = |n: usize| Instrument {
        etf: false,
        key: format!("NSE_EQ|N{n:04}"),
        symbol: format!("N{n:04}"),
        series: "EQ".into(),
        tick: Price::parse("0.05").unwrap(),
    };
    let universe: Vec<_> = (0..2_779).map(name).collect();
    let mut c = super::super::tests::config(Path::new("fixture"));
    c.index_feeds.enabled = true;
    c.quote_keys.prefixes.push("NSE_INDEX|".into());
    let settings = Settings {
        mode: Mode::Ltpc,
        depth_mode: "full".into(),
        max_connections: 2,
        derivatives: families::Derivatives {
            underlyings: vec![
                "NSE_INDEX|Nifty 50".into(),
                "NSE_INDEX|Nifty Fin Service".into(),
            ],
            ..families::Derivatives::default()
        },
        ..Settings::default()
    };
    settings.validate().unwrap();
    let keys = subscription_keys(&c, &universe, &settings).unwrap();
    // Every name streams; a family spot already in the index list is not repeated.
    assert_eq!(keys.len(), 2_779 + c.index_feeds.keys.len() + 1);
    assert!(keys.contains(&"NSE_INDEX|Nifty Fin Service".to_owned()));
    assert!(keys.len() <= SocketMode::Ltpc.limit());
    let too_many: Vec<_> = (0..SocketMode::Ltpc.limit()).map(name).collect();
    assert!(subscription_keys(&c, &too_many, &settings).is_err());
}

#[test]
fn derivative_families_need_the_full_socket_and_fit_its_limit() {
    let full = Settings {
        mode: Mode::Ltpc,
        depth_mode: "full".into(),
        max_connections: 2,
        derivatives: families::Derivatives {
            underlyings: vec!["NSE_INDEX|Nifty 50".into(), "NSE_INDEX|Nifty Bank".into()],
            ..families::Derivatives::default()
        },
        ..Settings::default()
    };
    full.validate().unwrap();
    // 2 underlyings x (2 expiries x 21 strikes x 2 sides + 2 futures).
    assert_eq!(full.derivatives.max_keys(), 172);
    for broken in [
        Settings {
            max_connections: 1,
            ..full.clone()
        },
        Settings {
            depth_mode: "rest".into(),
            ..full.clone()
        },
    ] {
        assert!(broken.validate().is_err());
    }
    let mut oversized = full.clone();
    oversized.derivatives.underlyings = (0..8).map(|n| format!("NSE_INDEX|I{n}")).collect();
    oversized.derivatives.strikes_each_side = 50;
    assert!(oversized.validate().is_err());
    let mut invented = full.clone();
    invented.derivatives.underlyings = vec!["NSE_EQ|A".into()];
    assert!(invented.validate().is_err());
    let mut repeated = full;
    repeated.derivatives.underlyings = vec!["NSE_INDEX|Nifty 50".into(); 2];
    assert!(repeated.validate().is_err());
}

#[test]
fn serialized_defaults_keep_open_books_and_policies_bound() {
    // The book binding hashes the serialized paper config and the policy
    // digest hashes the planner, defaults included. Changing one of these
    // defaults refuses every open book (`original_paper_book_changed`) or
    // changes the policy mid-session. Ship a new value as host config.
    assert_eq!(
        serde_json::to_value(crate::runtime::config::QuoteKeySettings::default()).unwrap()["max_keys"],
        200
    );
    let defaults = serde_json::to_value(Settings::default()).unwrap();
    assert_eq!(defaults["rest_batch_size"], 200);
    // Settings added later stay out of the digest until a host sets them.
    assert!(defaults.get("derivatives").is_none());
    let configured: Settings = serde_json::from_value(json!({
        "mode": "ltpc", "depth_mode": "full", "max_connections": 2,
        "derivatives": {"underlyings": ["NSE_INDEX|Nifty 50"]}
    }))
    .unwrap();
    assert_eq!(
        serde_json::to_value(&configured).unwrap()["derivatives"]["strikes_each_side"],
        10
    );
}

#[test]
fn a_pushed_touch_is_executable_for_two_seconds_on_its_original_receipt() {
    use crate::runtime::strategy::selection::executable;
    let key = "NSE_EQ|A";
    let allowed = BTreeSet::from([key.to_owned()]);
    let pushed = |receipt| {
        decode(&full_fixture(), receipt, 0, &allowed)
            .unwrap()
            .points
            .remove(key)
            .unwrap()
    };
    let instrument = Instrument {
        etf: false,
        key: key.into(),
        symbol: "A".into(),
        series: "EQ".into(),
        tick: Price::parse("0.05").unwrap(),
    };
    let mut scan = Scanner::default();
    let sample = scan.samples.entry(key.into()).or_default();
    assert!(observe_depth(sample, &instrument, &pushed(1_001)).unwrap());
    let quote = executable(&scan, key, 1_001).unwrap();
    assert_eq!((quote.source, quote.receipt), (1_000, 1_001));
    assert_eq!((quote.bid_units, quote.ask_units), (11, 7));
    // The gate counts from the push's own clocks, never the reading clock.
    assert!(executable(&scan, key, 3_000).is_some());
    assert!(executable(&scan, key, 3_001).is_none());
    // A replayed receipt cannot renew the quote.
    let sample = scan.samples.get_mut(key).unwrap();
    assert!(!observe_depth(sample, &instrument, &pushed(1_001)).unwrap());
    assert_eq!(
        scan.samples[key].executable.as_ref().unwrap().receipt,
        1_001
    );
    // A touch off the instrument's tick grid is never executable.
    let coarse = Instrument {
        tick: Price::parse("1").unwrap(),
        ..instrument
    };
    let mut scan = Scanner::default();
    let sample = scan.samples.entry(key.into()).or_default();
    observe_depth(sample, &coarse, &pushed(1_001)).unwrap();
    assert!(executable(&scan, key, 1_001).is_none());
}

#[test]
fn a_dropped_socket_falls_back_to_rest_for_its_own_keys_only() {
    let settings = Settings {
        mode: Mode::Ltpc,
        depth_mode: "full".into(),
        max_connections: 2,
        ..Settings::default()
    };
    let now = millis();
    let cash = "NSE_EQ|A".to_owned();
    let option = "NSE_FO|26000CE".to_owned();
    let ltpc_points = decode(
        &frame(now - 5, 100.0),
        now,
        0,
        &BTreeSet::from([cash.clone()]),
    )
    .unwrap()
    .points;
    let mut full_points = decode(&full_fixture(), now, 0, &BTreeSet::from([cash.clone()]))
        .unwrap()
        .points;
    let pushed = full_points.remove(&cash).unwrap();
    full_points.insert(option.clone(), pushed);
    let live = |points: BTreeMap<String, Point>| Socket {
        connected: true,
        connected_since: Some(now),
        last_activity: Some(now),
        last_tick: Some(now),
        keys: points.keys().map(|key| (key.clone(), now)).collect(),
        points,
        ..Socket::default()
    };
    let both = || Cache {
        ltpc: live(ltpc_points.clone()),
        full: live(full_points.clone()),
        screening_keys: BTreeSet::from([cash.clone()]),
        ..Cache::default()
    };
    let snapshot = worker(both(), settings.clone()).snapshot().unwrap();
    assert!(!snapshot.fallback && snapshot.full_live);
    assert!(snapshot.points.contains_key(&cash));
    assert!(snapshot.full[&option].depth.is_some());
    assert_eq!(snapshot.health["sockets"]["full"]["state"], "streaming");
    assert_eq!(snapshot.health["sockets"]["ltpc"]["state"], "streaming");
    assert_eq!(snapshot.health["connections"], 2);

    // A strike that never ticks is silent on its own: socket B stays live and
    // only that key belongs to the REST chain read. The fixture's provider
    // clocks are old, so the fresh key carries the reading clock.
    // `snapshot.carried` names held, shortlist (even with no active strategy)
    // and tape keys on the live socket, never chain or derivative family keys.
    let held = "NSE_EQ|HELD".to_owned();
    let tape = "NSE_EQ|TAPE".to_owned();
    let family = "NSE_FO|FAM".to_owned();
    let mut cache = both();
    cache.held = BTreeSet::from([held.clone()]);
    cache.shortlist_keys = BTreeSet::from([cash.clone()]);
    cache.tape_keys = BTreeSet::from([tape.clone()]);
    cache.full.keys.extend(
        [held, cash.clone(), tape.clone(), family]
            .into_iter()
            .map(|k| (k, now)),
    );
    cache.mix.chain_keys = BTreeSet::from([option.clone(), "NSE_FO|26000PE".to_owned()]);
    if let Some(depth) = cache
        .full
        .points
        .get_mut(&option)
        .and_then(|point| point.depth.as_mut())
    {
        depth.clock = nivra_core::intraday::Clock::at(now - 5, now);
    }
    let snapshot = worker(cache, settings.clone()).snapshot().unwrap();
    assert!(snapshot.full_live);
    assert_eq!(snapshot.chain_silent, vec!["NSE_FO|26000PE"]);
    assert_eq!(
        snapshot.carried,
        BTreeSet::from(["NSE_EQ|A".to_owned(), "NSE_EQ|HELD".to_owned(), tape])
    );
    assert_eq!(snapshot.health["sockets"]["full"]["chain_silent"], 1);
    assert_eq!(snapshot.health["sockets"]["full"]["state"], "streaming");

    // Socket B down: depth goes to REST, screening keeps streaming.
    let mut cache = both();
    cache.shortlist_keys = BTreeSet::from([cash.clone()]);
    cache.full.connected = false;
    cache.full.last_error = Some("feed_closed");
    let snapshot = worker(cache, settings.clone()).snapshot().unwrap();
    assert!(!snapshot.fallback);
    assert!(!snapshot.full_live);
    assert!(snapshot.carried.is_empty());
    assert!(snapshot.full.is_empty());
    assert!(snapshot.points.contains_key(&cash));
    assert_eq!(snapshot.health["state"], "streaming");
    assert_eq!(snapshot.health["screening_only"], true);
    assert_eq!(snapshot.health["sockets"]["full"]["state"], "rest_fallback");
    assert_eq!(snapshot.health["sockets"]["full"]["reason"], "feed_closed");

    // Socket A down: screening goes to REST, the chain keeps streaming.
    let mut cache = both();
    cache.ltpc.connected = false;
    let snapshot = worker(cache, settings.clone()).snapshot().unwrap();
    assert!(snapshot.fallback);
    assert!(snapshot.full_live);
    assert!(snapshot.points.is_empty());
    assert!(snapshot.full[&option].depth.is_some());
    assert_eq!(snapshot.health["state"], "rest_fallback");

    // One connection allowed: socket B never opens and says why.
    let mut cache = both();
    cache.full_off = Some("feed_full_needs_two_connections");
    let snapshot = worker(cache, settings).snapshot().unwrap();
    assert!(!snapshot.full_live);
    assert_eq!(snapshot.health["sockets"]["full"]["enabled"], false);
    assert_eq!(
        snapshot.health["sockets"]["full"]["reason"],
        "feed_full_needs_two_connections"
    );
}

#[test]
fn held_frames_in_one_receipt_millisecond_keep_their_arrival_order() {
    let key = "NSE_FO|26000CE".to_string();
    let cache = Arc::new(Mutex::new(Cache::default()));
    let settings = Settings::default();
    let (mut link, _) = full_link(&settings, &cache);
    link.current = BTreeSet::from([key.clone()]);
    cache.lock().unwrap().held.insert(key.clone());
    let mut mock = Mock {
        revision: "fixture".into(),
        polls: VecDeque::new(),
        subscriptions: Vec::new(),
        changes: Vec::new(),
        active: false,
    };
    // Three frames inside one receipt millisecond. The second shares both
    // clocks with the first, so only arrival order separates them; the third
    // advances the provider's source time.
    link.ingest(&mut mock, &option_frame(&key, 1_000, 119.95, 120.05), 1_001);
    link.ingest(&mut mock, &option_frame(&key, 1_000, 89.95, 90.05), 1_001);
    link.ingest(&mut mock, &option_frame(&key, 1_001, 79.95, 80.05), 1_001);
    let updates: Vec<_> = link
        .cache
        .lock()
        .unwrap()
        .depth_updates
        .held
        .iter()
        .cloned()
        .collect();
    assert_eq!(updates.len(), 3, "every same-millisecond frame is queued");
    let instrument = Instrument {
        etf: false,
        key: key.clone(),
        symbol: "NIFTY 26000 CE".into(),
        series: "CE".into(),
        tick: Price::parse("0.05").unwrap(),
    };
    let mut sample = nivra_core::execution::Sample::default();
    let mut bids = Vec::new();
    for (_, point) in updates {
        observe_depth(&mut sample, &instrument, &point).unwrap();
        bids.push(sample.executable.as_ref().map(|quote| quote.bid));
    }
    let price = |v: &str| Price::parse(v).unwrap();
    assert_eq!(
        bids,
        [
            Some(price("119.95")),
            Some(price("89.95")),
            Some(price("79.95"))
        ],
        "each frame moves the touch, so a stop-crossing frame is not lost"
    );
}

#[test]
fn a_full_held_queue_keeps_the_newest_frames_and_exposes_the_gap() {
    let key = "NSE_EQ|A".to_string();
    let mut queue = Cache {
        held: BTreeSet::from([key.clone()]),
        ..Cache::default()
    };
    let point = |receipt: i64| Point {
        price: Price::parse("100").unwrap(),
        source: receipt,
        receipt,
        sequence: 0,
        last_trade: receipt,
        prior_close: None,
        depth: None,
        open_interest: None,
        buy_quantity: None,
        sell_quantity: None,
    };
    for receipt in 1..=cache::HELD_QUEUE_LIMIT as i64 + 1 {
        queue.queue_held(key.clone(), point(receipt));
    }
    assert_eq!(queue.depth_updates.held.len(), cache::HELD_QUEUE_LIMIT);
    assert_eq!(queue.depth_updates.held_dropped, 1);
    assert_eq!(
        queue.depth_updates.held.front().unwrap().1.receipt,
        2,
        "the oldest frame gives way, so protection sees the current touch"
    );
    assert_eq!(
        queue.depth_updates.held.back().unwrap().1.receipt,
        cache::HELD_QUEUE_LIMIT as i64 + 1,
        "the newest frame stays"
    );
}

/// #76: a key that silently stops ticking is indistinguishable from a quiet
/// market while the socket is alive. The socket subscribes three keys, one
/// frame prices one of them, and health must name the two that never ticked
/// (silent, since subscription) rather than counting them as a quiet book.
#[test]
fn key_health_names_silent_and_stale_keys_with_their_family_and_since() {
    let moving = "NSE_EQ|A".to_owned();
    let quiet = "NSE_EQ|QUIET".to_owned();
    let chain = "NSE_FO|CHAIN".to_owned();
    let settings = Settings {
        reconnect_initial_ms: 100,
        ..Settings::default()
    };
    let cache = Arc::new(Mutex::new(Cache {
        ltpc: Socket {
            connected: true,
            last_activity: Some(1000),
            ..Socket::default()
        },
        held: BTreeSet::from([moving.clone(), quiet.clone()]),
        mix: cache::FullMix {
            held: 2,
            chain: 1,
            chain_keys: BTreeSet::from([chain.clone()]),
            ..cache::FullMix::default()
        },
        ..Cache::default()
    }));
    let (mut link, wanted) = full_link(&settings, &cache);
    *wanted.lock().unwrap() = Wanted {
        demand: FullDemand {
            held: BTreeSet::from([moving.clone(), quiet.clone()]),
            chain: vec![chain.clone()],
            shortlist: vec!["NSE_EQ|SHORT".to_owned()],
            ..FullDemand::default()
        },
        generation: 1,
    };
    let mut transport = Mock {
        revision: "fixture".into(),
        polls: VecDeque::new(),
        subscriptions: vec![],
        changes: vec![],
        active: false,
    };
    link.step(&mut transport, 1000);
    transport
        .polls
        .push_back(Ok(Poll::Data(full_fixture(), 1001)));
    link.step(&mut transport, 1001);
    let health = cache.lock().unwrap().health(1001, &settings);
    let keys = &health["sockets"]["full"]["key_health"];
    assert_eq!(keys["subscribed"], 4);
    assert_eq!(keys["live"], 1, "one frame priced NSE_EQ|A");
    assert_eq!(keys["stale"], 0);
    assert_eq!(keys["silent"], 3);
    assert_eq!(keys["state"], "silent");
    assert_eq!(keys["silent_since_ms"], 1000, "since subscription");
    assert_eq!(keys["silent_age_ms"], 1);
    assert_eq!(keys["silent_families"]["held"], 1);
    assert_eq!(keys["silent_families"]["chain"], 1);
    assert_eq!(keys["silent_families"]["shortlist"], 1);
    assert_eq!(
        keys["silent_keys"],
        serde_json::json!([quiet, "NSE_EQ|SHORT", chain])
    );
    assert_eq!(keys["stale_keys"], serde_json::json!([]));
    // The top level aggregates both sockets by key without rows per key.
    assert_eq!(health["key_health"]["silent"], 3);
    assert_eq!(health["key_health"]["state"], "silent");

    // The priced key ages past the executable bound: stale, not live.
    let later = 1001 + nivra_core::market::MAX_FINANCIAL_AGE_MS + 1;
    let health = cache.lock().unwrap().health(later, &settings);
    let keys = &health["sockets"]["full"]["key_health"];
    assert_eq!(keys["live"], 0);
    assert_eq!(keys["stale"], 1);
    assert_eq!(keys["stale_keys"], serde_json::json!([moving]));
    assert_eq!(keys["stale_families"]["held"], 1);
    assert_eq!(keys["stale_since_ms"], 1001);
    assert_eq!(
        keys["stale_age_ms"],
        nivra_core::market::MAX_FINANCIAL_AGE_MS + 1
    );
    assert_eq!(keys["state"], "silent");
    assert_eq!(health["key_health"]["stale"], 1);
    assert_eq!(health["key_health"]["silent"], 3);
}

/// A reconnect clears the subscription, so a key that was live before is
/// silent again rather than stale from its old receipt.
#[test]
fn a_reconnected_socket_forgets_keys_it_no_longer_holds() {
    let key = "NSE_EQ|A".to_owned();
    let settings = Settings {
        reconnect_initial_ms: 100,
        ..Settings::default()
    };
    let cache = Arc::new(Mutex::new(Cache::default()));
    let (mut link, wanted) = full_link(&settings, &cache);
    *wanted.lock().unwrap() = Wanted {
        demand: FullDemand {
            held: BTreeSet::from([key.clone()]),
            ..FullDemand::default()
        },
        generation: 1,
    };
    let mut transport = Mock {
        revision: "fixture".into(),
        polls: VecDeque::new(),
        subscriptions: vec![],
        changes: vec![],
        active: false,
    };
    link.step(&mut transport, 1000);
    transport
        .polls
        .push_back(Ok(Poll::Data(full_fixture(), 1001)));
    link.step(&mut transport, 1001);
    assert_eq!(
        cache.lock().unwrap().health(1001, &settings)["sockets"]["full"]["key_health"]["live"],
        1
    );
    *wanted.lock().unwrap() = Wanted {
        demand: FullDemand::default(),
        generation: 2,
    };
    link.step(&mut transport, 1002);
    let health = cache.lock().unwrap().health(1002, &settings);
    assert_eq!(health["sockets"]["full"]["key_health"]["subscribed"], 0);
    assert_eq!(health["sockets"]["full"]["key_health"]["silent"], 0);
    assert_eq!(health["sockets"]["full"]["key_health"]["stale"], 0);
}

#[test]
fn a_held_full_frame_queues_one_archive_envelope() {
    use crate::runtime::market_archive::normalize::capture_feed;
    use nivra_store::market_archive::FeedPurpose;

    let key = "NSE_FO|26000CE".to_string();
    let cache = Arc::new(Mutex::new(Cache::default()));
    let settings = Settings::default();
    let (mut link, _) = full_link(&settings, &cache);
    link.current = BTreeSet::from([key.clone()]);
    cache.lock().unwrap().held.insert(key.clone());
    let mut mock = Mock {
        revision: "fixture".into(),
        polls: VecDeque::new(),
        subscriptions: Vec::new(),
        changes: Vec::new(),
        active: false,
    };
    // Held since the last reconcile: its row renders under the cache lock.
    link.ingest(&mut mock, &option_frame(&key, 1_000, 119.95, 120.05), 1_001);
    // A key nobody acts on is neither queued for the book nor archived, even
    // when a reconcile named it and its row rendered before the lock.
    let other = "NSE_FO|26001CE";
    link.current.insert(other.to_string());
    link.archived = BTreeSet::from([key.clone(), other.to_string()]);
    link.ingest(&mut mock, &option_frame(other, 1_000, 99.95, 100.05), 1_001);
    // Named by the reconcile: rendered before the lock, the same bytes.
    link.ingest(&mut mock, &option_frame(&key, 1_000, 119.95, 120.05), 1_001);

    let (envelopes, dropped) = link.cache.lock().unwrap().take_archive();
    assert_eq!(dropped, 0);
    assert_eq!(envelopes.len(), 2);
    assert_eq!(envelopes[0], envelopes[1]);
    let batch = capture_feed(&envelopes[0]).unwrap();
    assert_eq!(batch.purpose, FeedPurpose::Held);
    assert_eq!(batch.receipt.received_ms, 1_001);
    assert_eq!(batch.observations.len(), 1);
    assert_eq!(batch.observations[0].instrument_key, key);
    assert_eq!(batch.observations[0].open_interest, Some(4_250_000));
}

#[test]
fn the_archive_queue_keeps_the_newest_frames_and_counts_the_rest() {
    use super::cache::{PUSH_ARCHIVE_LIMIT, PushArchive};

    let mut archive = PushArchive::default();
    for index in 0..=PUSH_ARCHIVE_LIMIT {
        archive.push(index.to_string());
    }
    assert_eq!(archive.dropped, 1);
    assert_eq!(archive.pending.len(), PUSH_ARCHIVE_LIMIT);
    assert_eq!(archive.pending.front().unwrap(), "1");
    assert_eq!(
        archive.pending.back().unwrap(),
        &PUSH_ARCHIVE_LIMIT.to_string()
    );
}
