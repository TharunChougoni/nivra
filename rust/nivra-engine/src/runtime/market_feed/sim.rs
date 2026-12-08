//! Local synthetic market feed driver for `nivra-tools live-sim`.
//! Uses the production `Cache`, `Link::ingest`, `Worker`, and protobuf wire
//! codec without any network socket or broker credential.
use super::{
    cache::{Cache, Socket},
    link::{Dynamic, Link, Wanted},
    network::{Poll, Transport},
    wire::{BookLevel, Feed, FeedKind, FullFeed, Ltpc, MarketFullFeed, MarketLevel, Response},
    *,
};
use nivra_core::finance::Price;
use prost::Message;

struct SimTransport;

impl Transport for SimTransport {
    fn revision(&self) -> std::result::Result<String, &'static str> {
        Ok("live-sim".into())
    }

    fn connect(&mut self, _mode: &str, _keys: &[String]) -> std::result::Result<(), &'static str> {
        Ok(())
    }

    fn subscription(
        &mut self,
        _method: &str,
        _mode: &str,
        _keys: &[String],
    ) -> std::result::Result<(), &'static str> {
        Ok(())
    }

    fn poll(&mut self) -> std::result::Result<Poll, &'static str> {
        Ok(Poll::Idle)
    }

    fn close(&mut self) {}
}

pub(in crate::runtime) struct SimFeeder {
    ltpc_link: Link,
    full_link: Link,
    transport: SimTransport,
}

pub(in crate::runtime) struct SimFeedSetup {
    pub cash_keys: Vec<String>,
    pub shortlist_keys: BTreeSet<String>,
    pub option_keys: BTreeSet<String>,
    pub index_key: String,
    pub now_ms: i64,
    pub settings: Settings,
    pub notify: super::super::controller_events::Notify,
}

impl SimFeeder {
    /// Build a connected pair of production `Worker` and local `SimFeeder`
    /// backed by one shared `Cache`.
    pub(in crate::runtime) fn new(setup: SimFeedSetup) -> (Worker, Self) {
        let SimFeedSetup {
            cash_keys,
            shortlist_keys,
            option_keys,
            index_key,
            now_ms,
            settings,
            notify,
        } = setup;
        let screening_keys: BTreeSet<String> = cash_keys.iter().cloned().collect();
        let mut ltpc_keys = cash_keys;
        ltpc_keys.push(index_key.clone());
        let ltpc_key_set: BTreeSet<String> = ltpc_keys.iter().cloned().collect();
        let mut full_key_set = shortlist_keys.clone();
        full_key_set.extend(option_keys.iter().cloned());

        let seed_price = Price::parse("100").expect("seed price");
        let spot_price = Price::parse("26042.90").expect("seed spot");
        let base_point = |price| Point {
            price,
            source: now_ms - 10,
            receipt: now_ms - 10,
            sequence: 0,
            last_trade: now_ms - 10,
            prior_close: Some(price),
            depth: None,
            open_interest: None,
            buy_quantity: None,
            sell_quantity: None,
        };
        let ltpc_points: BTreeMap<String, Point> = ltpc_key_set
            .iter()
            .map(|key| {
                let price = if key == &index_key {
                    spot_price
                } else {
                    seed_price
                };
                (key.clone(), base_point(price))
            })
            .collect();
        let ltpc_sub_times: BTreeMap<String, i64> = ltpc_key_set
            .iter()
            .map(|key| (key.clone(), now_ms))
            .collect();
        let full_sub_times: BTreeMap<String, i64> = full_key_set
            .iter()
            .map(|key| (key.clone(), now_ms))
            .collect();

        let mut cache_inner = Cache {
            ltpc: Socket {
                points: ltpc_points,
                connected: true,
                keys: ltpc_sub_times,
                last_tick: Some(now_ms),
                last_activity: Some(now_ms),
                connected_since: Some(now_ms),
                ..Socket::default()
            },
            full: Socket {
                connected: true,
                keys: full_sub_times,
                last_tick: Some(now_ms),
                last_activity: Some(now_ms),
                connected_since: Some(now_ms),
                ..Socket::default()
            },
            screening_keys: screening_keys.clone(),
            shortlist_keys: shortlist_keys.clone(),
            strategy_keys: shortlist_keys,
            option_strategy_keys: option_keys.clone(),
            index_keys: BTreeSet::from([index_key]),
            controller_notify: Some(notify),
            ..Cache::default()
        };
        cache_inner.mix.chain = option_keys.len();
        cache_inner.mix.chain_keys = option_keys;
        cache_inner.mix.shortlist = cache_inner.shortlist_keys.len();

        // What a reconcile leaves the Full link: its shortlist is archived.
        let archived = cache_inner.shortlist_keys.clone();
        let cache = Arc::new(Mutex::new(cache_inner));
        let wanted = Arc::new(Mutex::new(Wanted::default()));
        let ltpc_link = Link {
            mode: SocketMode::Ltpc,
            keys: ltpc_keys,
            dynamic: None,
            current: ltpc_key_set,
            archived: BTreeSet::new(),
            revision: Some("live-sim".into()),
            token_checked: now_ms,
            retry_ms: settings.reconnect_initial_ms,
            settings: settings.clone(),
            cache: cache.clone(),
        };
        let full_link = Link {
            mode: SocketMode::Full,
            keys: Vec::new(),
            dynamic: Some(Dynamic {
                wanted: wanted.clone(),
                families: None,
                generation: None,
                selected_at: now_ms,
            }),
            current: full_key_set,
            archived,
            revision: Some("live-sim".into()),
            token_checked: now_ms,
            retry_ms: settings.reconnect_initial_ms,
            settings: settings.clone(),
            cache: cache.clone(),
        };
        let worker = Worker {
            cache,
            cancelled: Default::default(),
            handles: Vec::new(),
            wanted: Some(wanted),
            universe: screening_keys,
            settings,
        };
        let feeder = Self {
            ltpc_link,
            full_link,
            transport: SimTransport,
        };
        (worker, feeder)
    }

    pub(in crate::runtime) fn encode_ltpc(
        key: &str,
        ltp: f64,
        prior_close: f64,
        source_ms: i64,
    ) -> Vec<u8> {
        Response {
            kind: 1,
            current_ts: source_ms,
            feeds: BTreeMap::from([(
                key.to_owned(),
                Feed {
                    kind: Some(FeedKind::Ltpc(Ltpc {
                        ltp,
                        ltt: source_ms,
                        ltq: 5,
                        cp: prior_close,
                    })),
                },
            )]),
            market_info: None,
        }
        .encode_to_vec()
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::runtime) fn encode_full(
        key: &str,
        ltp: f64,
        prior_close: f64,
        bid: f64,
        ask: f64,
        bid_units: i64,
        ask_units: i64,
        atp: f64,
        vtt: i64,
        oi: f64,
        source_ms: i64,
    ) -> Vec<u8> {
        let levels = vec![
            BookLevel {
                bid_units,
                bid,
                ask_units,
                ask,
            },
            BookLevel {
                bid_units: bid_units / 2,
                bid: ((bid - 0.05) * 20.0).round() / 20.0,
                ask_units: ask_units / 2,
                ask: ((ask + 0.05) * 20.0).round() / 20.0,
            },
        ];
        Response {
            kind: 1,
            current_ts: source_ms,
            feeds: BTreeMap::from([(
                key.to_owned(),
                Feed {
                    kind: Some(FeedKind::Full(FullFeed {
                        market: Some(MarketFullFeed {
                            ltpc: Some(Ltpc {
                                ltp,
                                ltt: source_ms,
                                ltq: 10,
                                cp: prior_close,
                            }),
                            levels: Some(MarketLevel { levels }),
                            atp,
                            vtt,
                            oi,
                            tbq: 50_000.0,
                            tsq: 45_000.0,
                        }),
                    })),
                },
            )]),
            market_info: None,
        }
        .encode_to_vec()
    }

    pub(in crate::runtime) fn ingest_ltpc(&mut self, bytes: &[u8], receipt_ms: i64) {
        self.ltpc_link
            .ingest(&mut self.transport, bytes, receipt_ms);
    }

    pub(in crate::runtime) fn ingest_full(&mut self, bytes: &[u8], receipt_ms: i64) {
        self.full_link
            .ingest(&mut self.transport, bytes, receipt_ms);
    }

    /// Returns `(total_ticks, invalid_ticks)` across both sockets.
    pub(in crate::runtime) fn counts(&self) -> (u64, u64) {
        let cache = self.ltpc_link.cache.lock().expect("sim cache lock");
        (
            cache.ltpc.ticks_total + cache.full.ticks_total,
            cache.ltpc.invalid + cache.full.invalid,
        )
    }
}
