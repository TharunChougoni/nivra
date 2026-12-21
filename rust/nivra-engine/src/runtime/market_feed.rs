//! Upstox V3 market data on two sockets. Socket A streams the whole cash
//! universe and the index keys in LTPC mode. Socket B streams first-level
//! depth in Full mode for held names, the shortlist, the tradeable option
//! chain and the derivative context families. Upstox applies key limits per
//! socket, so one mode per socket gets that mode's individual limit.
pub(super) mod archive;
mod cache;
pub(crate) use cache::Cache;
pub(super) mod families;
mod link;
mod network;
mod settings;
pub(super) mod sim;
pub(crate) mod wire;

use super::subscription_plan::{FullDemand, SocketMode, changes, full_plan};
use super::*;
pub(super) use cache::DepthUpdates;
use families::Families;
use link::{ConnectionPermit, Dynamic, Link, Wanted};
use network::{Network, Poll, Transport};
use nivra_core::{
    execution::{Instrument, Scanner},
    finance::CashOrderGrid,
    market::MAX_FINANCIAL_AGE_MS,
};
use serde_json::{Value, json};
pub(crate) use settings::{Mode, Settings};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};
pub(super) use wire::Point;
use wire::{Decoded, decode};

/// Socket A's keys: the validated cash universe, the configured index keys
/// and the derivative families' underlyings, which give their spots.
pub(super) fn subscription_keys(
    c: &Config,
    instruments: &[Instrument],
    settings: &Settings,
) -> Result<Vec<String>> {
    if instruments.is_empty() {
        return Err("feed_ltpc_subscription_limit".into());
    }
    let mut keys = instruments
        .iter()
        .map(|i| i.key.clone())
        .collect::<Vec<_>>();
    if c.index_feeds.enabled {
        keys.extend(c.index_feeds.keys.iter().cloned());
    }
    if keys.iter().collect::<BTreeSet<_>>().len() != keys.len() {
        return Err("feed_duplicate_instruments".into());
    }
    for underlying in &settings.derivatives.underlyings {
        if !keys.contains(underlying) {
            keys.push(underlying.clone());
        }
    }
    if keys.len() > SocketMode::Ltpc.limit() {
        return Err("feed_ltpc_subscription_limit".into());
    }
    Ok(keys)
}

/// What socket B should carry besides the derivative families.
pub(super) struct Demand<'a> {
    /// Held positions. Never dropped.
    pub held: &'a [Instrument],
    /// The tradeable option chain.
    pub chain: &'a [Instrument],
    /// The strategy and ranking shortlist, best first.
    pub ranked: Vec<String>,
    /// The research tape's watched names, most recently ranked first. They
    /// ride this socket so their depth is pushed and archived instead of
    /// polled by REST (#53); the socket takes the ones it has room for.
    pub tape: Vec<String>,
    /// Route shortlist depth to the strategy inputs.
    pub notify_strategy: bool,
    /// Route these chain contracts' depth to the options strategy as it
    /// arrives. The rest of the chain follows the snapshot cadence.
    pub notify_chain: Vec<String>,
}

/// One read of both sockets for the book writer.
pub(super) struct Snapshot {
    /// Screening prices from socket A with socket B's newer price and depth
    /// attached. Empty while socket A is in fallback.
    pub points: BTreeMap<String, Point>,
    /// Socket B points the book does not drain (chain and families). Empty
    /// while socket B is down.
    pub full: BTreeMap<String, Point>,
    pub health: Value,
    /// Chain keys socket B has not touched inside the executable bound. Empty
    /// while the whole socket is down: the caller then reads the whole chain.
    pub chain_silent: Vec<String>,
    /// Held, shortlist and research-tape keys the live socket carries. Every
    /// other key of those groups is the unstreamed tail the REST depth read
    /// still covers (#53).
    pub carried: BTreeSet<String>,
    pub fallback: bool,
    pub full_live: bool,
    pub now: i64,
    pub activity: Option<i64>,
    /// Derivative families as context for models and the dashboard.
    pub derivatives: Option<Value>,
}

pub(super) struct Worker {
    cache: Arc<Mutex<Cache>>,
    cancelled: Arc<AtomicBool>,
    handles: Vec<thread::JoinHandle<()>>,
    wanted: Option<Arc<Mutex<Wanted>>>,
    universe: BTreeSet<String>,
    pub settings: Settings,
}

impl Worker {
    pub fn start(
        c: &Config,
        instruments: &[Instrument],
        settings: Settings,
        notify: super::controller_events::Notify,
    ) -> Result<Self> {
        settings.validate()?;
        let keys = subscription_keys(c, instruments, &settings)?;
        let full_off = if !settings.full_depth() {
            Some("depth_mode_rest")
        } else if !settings.full_socket() {
            Some("feed_full_needs_two_connections")
        } else {
            None
        };
        let permits = (0..if full_off.is_none() { 2 } else { 1 })
            .map(|_| ConnectionPermit::acquire(settings.max_connections))
            .collect::<Result<Vec<_>>>()?;
        let universe = instruments
            .iter()
            .map(|i| i.key.clone())
            .collect::<BTreeSet<_>>();
        let cache = Arc::new(Mutex::new(Cache {
            screening_keys: universe.clone(),
            index_keys: c.index_feeds.keys.iter().cloned().collect(),
            controller_notify: Some(notify),
            full_off,
            ..Cache::default()
        }));
        let cancelled = Arc::new(AtomicBool::new(false));
        let link = |mode, keys: Vec<String>, dynamic| Link {
            mode,
            keys,
            dynamic,
            current: BTreeSet::new(),
            archived: BTreeSet::new(),
            revision: None,
            token_checked: 0,
            retry_ms: settings.reconnect_initial_ms,
            settings: settings.clone(),
            cache: cache.clone(),
        };
        let wanted = full_off
            .is_none()
            .then(|| Arc::new(Mutex::new(Wanted::default())));
        let mut links = vec![link(SocketMode::Ltpc, keys, None)];
        if let Some(wanted) = &wanted {
            links.push(link(
                SocketMode::Full,
                Vec::new(),
                Some(Dynamic {
                    wanted: wanted.clone(),
                    families: None,
                    generation: None,
                    selected_at: 0,
                }),
            ));
        }
        let mut handles = Vec::new();
        for (mut link, permit) in links.into_iter().zip(permits) {
            let mut network = Network {
                settings: settings.clone(),
                client: data::Client::new(&c.market_data_transport)?,
                config: c.clone(),
                socket: None,
            };
            let cancel = cancelled.clone();
            let derivatives = settings.derivatives.clone();
            let config = c.clone();
            handles.push(
                thread::Builder::new()
                    .name(format!("upstox-{}", link.mode.wire()))
                    .spawn(move || {
                        let _permit = permit;
                        if let Some(dynamic) = &mut link.dynamic
                            && !derivatives.underlyings.is_empty()
                        {
                            // The BOD read runs here, never on the book thread.
                            let loaded = Families::load(&config, &derivatives);
                            if let Ok(mut cache) = link.cache.lock() {
                                match &loaded {
                                    Ok(families) => {
                                        cache.mix.contracts = families.contracts();
                                        cache.mix.master_session = Some(families.session());
                                        cache.mix.suspended_contracts =
                                            families.suspended_contracts();
                                    }
                                    Err(error) => {
                                        cache.mix.families_reason =
                                            Some(failure_code(error.as_ref()));
                                    }
                                }
                            }
                            dynamic.families = loaded.ok();
                        }
                        while !cancel.load(Ordering::Acquire) {
                            if !link.step(&mut network, millis()) {
                                thread::sleep(Duration::from_millis(
                                    link.settings.worker_idle_sleep_ms,
                                ));
                            }
                        }
                        network.close();
                    })?,
            );
        }
        Ok(Self {
            cache,
            cancelled,
            handles,
            wanted,
            universe,
            settings,
        })
    }

    /// Pin holdings and the chain on socket B and promote the shortlist.
    pub fn set_full_demand(&self, demand: Demand<'_>) -> Result<()> {
        let Some(wanted) = &self.wanted else {
            return Ok(());
        };
        let held: BTreeSet<String> = demand.held.iter().map(|i| i.key.clone()).collect();
        let slots = self.settings.shortlist_size;
        let shortlist: Vec<String> = demand
            .ranked
            .into_iter()
            .filter(|key| self.universe.contains(key) && !held.contains(key))
            .take(slots.saturating_sub(held.len()))
            .collect();
        let tape: Vec<String> = demand
            .tape
            .into_iter()
            .filter(|key| {
                self.universe.contains(key) && !held.contains(key) && !shortlist.contains(key)
            })
            .collect();
        let next = FullDemand {
            chain: demand.chain.iter().map(|i| i.key.clone()).collect(),
            shortlist: shortlist.clone(),
            tape,
            held: held.clone(),
            families: Vec::new(),
        };
        {
            let mut cache = self.cache.lock().map_err(|_| "feed_cache_unavailable")?;
            cache.held = held;
            for instrument in demand.held {
                // A receipt can arrive between the entry fill and pinning.
                let updates = &mut cache.depth_updates;
                if let Some(point) = updates
                    .prospects
                    .remove(&instrument.key)
                    .or_else(|| updates.chain.remove(&instrument.key))
                {
                    cache.queue_held(instrument.key.clone(), point);
                }
            }
            cache.strategy_keys = if demand.notify_strategy {
                shortlist.into_iter().collect()
            } else {
                BTreeSet::new()
            };
            cache.option_strategy_keys = demand.notify_chain.into_iter().collect();
            let Cache {
                strategy_keys,
                option_strategy_keys,
                depth_updates,
                ..
            } = &mut *cache;
            depth_updates
                .prospects
                .retain(|key, _| strategy_keys.contains(key));
            depth_updates
                .chain
                .retain(|key, _| option_strategy_keys.contains(key));
        }
        let mut wanted = wanted.lock().map_err(|_| "feed_promotions_unavailable")?;
        if wanted.demand != next {
            wanted.demand = next;
            wanted.generation = wanted.generation.wrapping_add(1);
        }
        Ok(())
    }

    /// The newest screening price of one key, without a whole snapshot.
    pub fn price(&self, key: &str) -> Result<Option<Point>> {
        let cache = self.cache.lock().map_err(|_| "feed_cache_unavailable")?;
        Ok(cache.ltpc.points.get(key).cloned())
    }

    pub fn drain_depth(&self) -> Result<DepthUpdates> {
        let mut cache = self.cache.lock().map_err(|_| "feed_cache_unavailable")?;
        Ok(std::mem::take(&mut cache.depth_updates))
    }

    /// Take the pushed receipts the feed accepted for the archive, with the
    /// count that gave way past the queue limit.
    pub fn drain_archive(&self) -> Result<(Vec<String>, u64)> {
        let mut cache = self.cache.lock().map_err(|_| "feed_cache_unavailable")?;
        Ok(cache.take_archive())
    }

    /// Health is judged against a clock read under the cache lock, never a
    /// loop-start sample: a tick received after that sample has a negative age
    /// and was misread as stale once per slow (history/readiness) loop (#34).
    pub fn snapshot(&self, include_points: bool) -> Result<Snapshot> {
        self.snapshot_at(millis(), include_points)
    }

    pub(super) fn snapshot_at(&self, now: i64, include_points: bool) -> Result<Snapshot> {
        let (
            fallback,
            full_live,
            full,
            mut points,
            derivatives_inputs,
            chain_silent,
            carried,
            health_capture,
            activity,
        ) = {
            let cache = self.cache.lock().map_err(|_| "feed_cache_unavailable")?;
            let fallback = cache.fallback(now, &self.settings);
            let full_live = cache.full_live(now, &self.settings);
            // Notifications apply drained receipts in order, ahead of strategy replies.
            let full: BTreeMap<String, Point> = if full_live && include_points {
                cache
                    .full
                    .points
                    .iter()
                    .map(|(key, point)| {
                        // The book drains held and strategy depth itself, so
                        // that depth is never copied here.
                        let drained = cache.held.contains(key) || cache.strategy_keys.contains(key);
                        let depth = if drained { None } else { point.depth.clone() };
                        (key.clone(), Point { depth, ..*point })
                    })
                    .collect()
            } else {
                BTreeMap::new()
            };
            let points = if fallback || !include_points {
                BTreeMap::new()
            } else {
                cache.ltpc.points.clone()
            };
            let derivatives_inputs = if include_points {
                cache
                    .mix
                    .master_session
                    .filter(|_| {
                        !self.settings.derivatives.underlyings.is_empty()
                            && cache.mix.families_reason.is_none()
                    })
                    .map(|session| {
                        (
                            Arc::clone(&cache.mix.contracts),
                            cache.mix.families.clone(),
                            session,
                            cache.mix.suspended_contracts,
                        )
                    })
            } else {
                None
            };
            let chain_silent = if full_live {
                cache.silent_chain(now)
            } else {
                Vec::new()
            };
            // A key this socket carries reads depth from its pushed frame. While
            // it is not live it carries nothing, so REST covers all its keys.
            let carried = if full_live {
                cache
                    .full
                    .keys
                    .keys()
                    .filter(|key| {
                        cache.held.contains(*key)
                            || cache.shortlist_keys.contains(*key)
                            || cache.strategy_keys.contains(*key)
                            || cache.tape_keys.contains(*key)
                    })
                    .cloned()
                    .collect()
            } else {
                BTreeSet::new()
            };
            let health_capture = cache.capture_health(now, &self.settings);
            let activity = cache.ltpc.last_activity;
            (
                fallback,
                full_live,
                full,
                points,
                derivatives_inputs,
                chain_silent,
                carried,
                health_capture,
                activity,
            )
        };
        // Patch only the Full-subscribed keys into the cloned LTPC map after
        // releasing the cache lock, avoiding 2,000 B-tree searches and inserts.
        if !fallback {
            for (key, pushed) in &full {
                if let Some(point) = points.get_mut(key) {
                    if pushed.source >= point.source && pushed.receipt >= point.receipt {
                        *point = pushed.clone();
                    } else {
                        point.depth = pushed.depth.clone();
                        point.open_interest = pushed.open_interest;
                    }
                }
            }
        }
        // Without the session's dated master there is no context to show: an
        // undated family must not be read as live.
        let derivatives = derivatives_inputs.map(|(contracts, families, session, suspended)| {
            families::context(&contracts, &families, &full, now, session, suspended)
        });
        let health = health_capture.into_json(now, &self.settings);
        Ok(Snapshot {
            points,
            full,
            health,
            chain_silent,
            carried,
            fallback,
            full_live,
            now,
            activity,
            derivatives,
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        // Cancellation is prompt for the controller even if DNS/TLS is still
        // completing on a reader. Its permit remains held until the socket closes.
        self.handles.clear();
    }
}

/// Merge prices from a healthy connection; original price/metadata receipts stay intact.
pub(super) fn observe_cache(
    scan: &mut Scanner,
    universe: &[Instrument],
    points: &BTreeMap<String, Point>,
    settings: &Settings,
    now: i64,
    activity: Option<i64>,
    mut feature_store: Option<&mut nivra_core::feature_store::FeatureStore>,
) -> Result<()> {
    for instrument in universe {
        let Some(point) = points.get(&instrument.key) else {
            // A name the socket has not priced keeps its REST price, which
            // the metadata walk renews; an old stream price stops counting.
            if let Some(sample) = scan.samples.get_mut(&instrument.key) {
                sample.scan_activity = None;
                if sample.price_kind.as_deref() == Some("ltpc") {
                    sample.fresh_for_ms = Some(MAX_FINANCIAL_AGE_MS);
                }
            }
            continue;
        };
        if activity.is_none_or(|at| {
            now.checked_sub(at)
                .is_none_or(|age| !(0..=settings.scan_activity_timeout_ms).contains(&age))
        }) {
            scan.missing(&instrument.key, "stale");
            continue;
        }
        // Fast path: when a symbol's LTPC receipt has not advanced since the
        // last pass and its screening state is already populated, only refresh
        // `scan_activity` instead of re-running feature/screen evaluation
        // across ~2,800 unchanged instruments every second.
        if let Some(sample) = scan.samples.get_mut(&instrument.key)
            && sample.seen == point.receipt
            && sample.source == Some(point.source)
            && sample.price_kind.as_deref() == Some("ltpc")
            && sample.diagnostic.is_none()
            && !sample.reason.is_empty()
            && sample.reason != "stale"
            && sample.market_fields_receipt.is_none_or(|at| {
                now.checked_sub(at).is_some_and(|age| {
                    (0..=if sample.metadata_preloaded {
                        settings.metadata_preload_max_age_ms
                    } else {
                        settings.metadata_stale_ms
                    })
                        .contains(&age)
                })
            })
        {
            sample.scan_activity = activity;
            sample.fresh_for_ms = Some(settings.scan_activity_timeout_ms);
            continue;
        }
        if let Some(store) = feature_store.as_deref_mut() {
            super::wide::observe_feature(store, &instrument.key, point.price, point.receipt);
        }
        observe_point(scan, instrument, point, settings, now, activity)?;
    }
    Ok(())
}

pub(super) fn observe_point(
    scan: &mut Scanner,
    instrument: &Instrument,
    point: &Point,
    settings: &Settings,
    now: i64,
    activity: Option<i64>,
) -> Result<bool> {
    let default_screens = nivra_core::execution::ScreenPolicy::default();
    let screens = scan.screens.as_ref().unwrap_or(&default_screens);
    let history_interval = scan.settings.history_sample_interval_ms;
    let history_max = scan.settings.history_max_samples;
    let sample = match scan.samples.get_mut(&instrument.key) {
        Some(sample) => sample,
        None => scan.samples.entry(instrument.key.clone()).or_default(),
    };
    let fresh_fields = sample
        .market_fields_receipt
        .filter(|at| {
            now.checked_sub(*at).is_some_and(|age| {
                (0..=if sample.metadata_preloaded {
                    settings.metadata_preload_max_age_ms
                } else {
                    settings.metadata_stale_ms
                })
                    .contains(&age)
            })
        })
        .and(sample.market_fields.as_ref());
    // Shortlist REST depth may have supplied a newer screening observation.
    // Retain its actual price clocks while the connection supplies eligibility.
    let (price, source, receipt) = if sample.seen > point.receipt
        && sample.source.is_some_and(|at| at >= point.source)
        && let (Some(current), Some(prior_source)) = (sample.current, sample.source)
    {
        (current, prior_source, sample.seen)
    } else {
        (point.price, point.source, point.receipt)
    };
    let fresh_clocks = [source, receipt]
        .into_iter()
        .all(|at| now.checked_sub(at).is_some_and(|age| age >= 0));
    let reason: &str = if !fresh_clocks {
        "stale"
    } else if let Some(fields) = fresh_fields {
        screens.reason(price.amount(), fields)?
    } else {
        "missing_market_fields"
    };
    sample.seen = receipt;
    sample.current = Some(price);
    sample.source = Some(source);
    if sample.reason != reason {
        sample.reason.clear();
        sample.reason.push_str(reason);
    }
    if reason != "stale" && (now - sample.last >= history_interval || sample.history.is_empty()) {
        sample.last = now;
        sample.history.push(price);
        if sample.history.len() > history_max {
            sample.history.remove(0);
        }
    }
    if sample.price_kind.as_deref() != Some("ltpc") {
        sample.price_kind = Some("ltpc".into());
    }
    sample.scan_activity = activity;
    sample.fresh_for_ms = Some(settings.scan_activity_timeout_ms);
    observe_depth(sample, instrument, point)
}

/// Pushed depth uses the instrument's tick grid and keeps the receipt clock.
/// Ordering is `Sample::observe_intraday`'s job: one rule covers a pushed
/// frame, a REST row and a replayed one.
pub(super) fn observe_depth(
    sample: &mut nivra_core::execution::Sample,
    instrument: &Instrument,
    point: &Point,
) -> Result<bool> {
    let Some(mut data) = point.depth.clone() else {
        return Ok(false);
    };
    if let Some(touch) = &data.touch {
        let grid = CashOrderGrid::new(1, instrument.tick)?;
        if grid.validate(1, touch.bid).is_err() || grid.validate(1, touch.ask).is_err() {
            data.touch = None;
        }
    }
    if !sample.observe_intraday(data) {
        return Ok(false);
    }
    // Open interest follows the Full frame that carried this touch.
    sample.open_interest = point.open_interest;
    Ok(true)
}
