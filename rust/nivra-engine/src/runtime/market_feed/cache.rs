//! What both sockets share with the book writer.
use super::families::{Contract, Selected};
use super::*;
use nivra_core::time::ExchangeDate;
use std::borrow::Cow;

/// Prospects can coalesce to the latest receipt. Held depth preserves
/// crosses that would disappear if the book only saw the latest touch.
#[derive(Default)]
pub(in crate::runtime) struct DepthUpdates {
    pub prospects: BTreeMap<String, Point>,
    /// Near-the-money contracts an options strategy watches, latest receipt each.
    pub chain: BTreeMap<String, Point>,
    pub held: VecDeque<(String, Point)>,
    /// Frames dropped because the held queue was full. The newest frames stay:
    /// protection needs the current touch, not the oldest one, and the count
    /// exposes the gap a bounded queue leaves.
    pub held_dropped: usize,
    pub reconnected: bool,
}

pub(super) const HELD_QUEUE_LIMIT: usize = 256;

/// Who needs a pushed touch. Held depth protects a position; shortlist depth
/// is a strategy observation, and so is the near-the-money chain. Chain
/// evidence reaches the option archive on its own cadence, not through the
/// pushed cash tape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::runtime) enum DepthClass {
    Held,
    Shortlist,
    Chain,
}

/// Pushed receipts waiting for the book writer to stage them. The spool, not
/// this queue, is the durable boundary; a burst beyond the limit keeps the
/// newest frames and counts the ones that gave way, like the held queue.
pub(super) const PUSH_ARCHIVE_LIMIT: usize = 512;

#[derive(Default)]
pub(in crate::runtime) struct PushArchive {
    pub pending: VecDeque<String>,
    pub dropped: u64,
}

impl PushArchive {
    pub fn push(&mut self, envelope: String) {
        if self.pending.len() == PUSH_ARCHIVE_LIMIT {
            self.pending.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.pending.push_back(envelope);
    }
}

/// The most keys one report names. The rest stay counted and grouped by
/// family: the universe is thousands of names, not a table.
pub(super) const KEY_SAMPLE: usize = 8;

/// One socket's prices and connection telemetry.
#[derive(Default)]
pub(super) struct Socket {
    pub points: BTreeMap<String, Point>,
    pub connected: bool,
    /// Every key subscribed on this socket and when that subscription began.
    /// A key that never ticks is silent, not a quiet market.
    pub keys: BTreeMap<String, i64>,
    pub last_tick: Option<i64>,
    pub last_activity: Option<i64>,
    pub last_error: Option<&'static str>,
    pub reconnects: u64,
    pub next_retry: i64,
    pub connected_since: Option<i64>,
    pub invalid: u64,
    pub ticks_total: u64,
    pub tick_buckets: VecDeque<(i64, u64)>,
}

/// One key's freshness against the executable bound.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum KeyState {
    Live,
    Stale,
    Silent,
}

impl KeyState {
    fn slot(self) -> usize {
        match self {
            Self::Live => 0,
            Self::Stale => 1,
            Self::Silent => 2,
        }
    }
}

/// Per-key freshness, grouped so a thousand silent names cost one row.
#[derive(Default)]
struct KeyReport {
    live: usize,
    stale: usize,
    silent: usize,
    /// The oldest last tick among stale keys: when that episode began.
    stale_since: Option<i64>,
    /// The earliest subscription among silent keys.
    silent_since: Option<i64>,
    families: BTreeMap<String, [usize; 3]>,
    stale_keys: BTreeSet<String>,
    silent_keys: BTreeSet<String>,
}

impl KeyReport {
    fn record(&mut self, key: &str, state: KeyState, at: i64, family: &str) {
        if let Some(counts) = self.families.get_mut(family) {
            counts[state.slot()] += 1;
        } else {
            let mut counts = [0; 3];
            counts[state.slot()] = 1;
            self.families.insert(family.to_owned(), counts);
        }
        match state {
            KeyState::Live => self.live = self.live.saturating_add(1),
            KeyState::Stale => {
                self.stale = self.stale.saturating_add(1);
                self.stale_keys.insert(key.to_owned());
                self.stale_since = Some(self.stale_since.map_or(at, |since| since.min(at)));
            }
            KeyState::Silent => {
                self.silent = self.silent.saturating_add(1);
                self.silent_keys.insert(key.to_owned());
                self.silent_since = Some(self.silent_since.map_or(at, |since| since.min(at)));
            }
        }
    }

    fn json(&self, now: i64) -> Value {
        let family = |slot: usize| {
            self.families
                .iter()
                .filter(|(_, counts)| counts[slot] > 0)
                .map(|(name, counts)| (name.clone(), Value::from(counts[slot])))
                .collect::<serde_json::Map<_, _>>()
        };
        json!({
            "subscribed": self.live + self.stale + self.silent,
            "live": self.live,
            "stale": self.stale,
            "silent": self.silent,
            "state": if self.silent > 0 {
                "silent"
            } else if self.stale > 0 {
                "stale"
            } else {
                "live"
            },
            "window_ms": MAX_FINANCIAL_AGE_MS,
            "stale_since_ms": self.stale_since,
            "stale_age_ms": self.stale_since.and_then(|since| now.checked_sub(since)),
            "silent_since_ms": self.silent_since,
            "silent_age_ms": self.silent_since.and_then(|since| now.checked_sub(since)),
            "stale_families": family(KeyState::Stale.slot()),
            "silent_families": family(KeyState::Silent.slot()),
            "stale_keys": self.stale_keys.iter().take(KEY_SAMPLE).collect::<Vec<_>>(),
            "silent_keys": self.silent_keys.iter().take(KEY_SAMPLE).collect::<Vec<_>>(),
        })
    }
}

impl Socket {
    pub fn subscribed(&self) -> usize {
        self.keys.len()
    }

    pub fn record_ticks(&mut self, receipt: i64, count: u64, window: i64) {
        self.ticks_total = self.ticks_total.saturating_add(count);
        while self
            .tick_buckets
            .front()
            .is_some_and(|(at, _)| receipt.saturating_sub(*at) >= window)
        {
            self.tick_buckets.pop_front();
        }
        if let Some((at, ticks)) = self.tick_buckets.back_mut()
            && *at == receipt
        {
            *ticks = ticks.saturating_add(count);
        } else {
            self.tick_buckets.push_back((receipt, count));
        }
    }

    /// Connected, with a message or heartbeat inside `timeout`.
    pub fn live(&self, now: i64, timeout: i64) -> bool {
        self.connected
            && self.last_activity.is_some_and(|at| {
                now.checked_sub(at)
                    .is_some_and(|age| (0..=timeout).contains(&age))
            })
    }

    fn metrics(&self, now: i64, settings: &Settings) -> SocketMetrics {
        let window_ticks: u64 = self
            .tick_buckets
            .iter()
            .filter(|(at, _)| {
                now.checked_sub(*at)
                    .is_some_and(|age| (0..settings.telemetry_window_ms).contains(&age))
            })
            .map(|(_, count)| count)
            .sum();
        SocketMetrics {
            connected: self.connected,
            keys: self.keys.len(),
            cached_keys: self.points.len(),
            ticks_total: self.ticks_total,
            tick_rate_per_s: window_ticks as f64 * 1000.0 / settings.telemetry_window_ms as f64,
            last_tick_age_ms: self.last_tick.and_then(|at| now.checked_sub(at)),
            last_heartbeat_age_ms: self.last_activity.and_then(|at| now.checked_sub(at)),
            reconnects: self.reconnects,
            invalid: self.invalid,
            next_retry_ms: self.next_retry,
            last_error: self.last_error,
            connected_since: self.connected_since,
        }
    }
}

struct SocketMetrics {
    connected: bool,
    keys: usize,
    cached_keys: usize,
    ticks_total: u64,
    tick_rate_per_s: f64,
    last_tick_age_ms: Option<i64>,
    last_heartbeat_age_ms: Option<i64>,
    reconnects: u64,
    invalid: u64,
    next_retry_ms: i64,
    last_error: Option<&'static str>,
    connected_since: Option<i64>,
}

impl SocketMetrics {
    fn json(&self) -> Value {
        json!({
            "connected": self.connected,
            "keys": self.keys,
            "cached_keys": self.cached_keys,
            "ticks_total": self.ticks_total,
            "tick_rate_per_s": self.tick_rate_per_s,
            "last_tick_age_ms": self.last_tick_age_ms,
            "last_heartbeat_age_ms": self.last_heartbeat_age_ms,
            "reconnects": self.reconnects,
            "invalid": self.invalid,
            "next_retry_ms": self.next_retry_ms,
            "reason": self.last_error,
        })
    }
}

struct FamilyHealth {
    underlying_key: String,
    options: usize,
    futures: usize,
    fresh_keys: usize,
    spot: Option<nivra_core::finance::Price>,
}

struct FullHealthData {
    metrics: SocketMetrics,
    key_report: KeyReport,
    full_live: bool,
    fresh_keys: usize,
    held: usize,
    chain: usize,
    chain_silent: usize,
    shortlist: usize,
    tape: usize,
    families: Vec<FamilyHealth>,
    families_reason: Option<String>,
}

/// Compact health snapshot captured under the cache lock; formatted to JSON
/// after releasing the lock so the feed reader thread is never stalled on JSON
/// serialization.
pub(super) struct HealthCapture {
    fallback: bool,
    full_live: bool,
    full_off: Option<&'static str>,
    ltpc_metrics: SocketMetrics,
    ltpc_fresh_keys: usize,
    ltpc_key_report: KeyReport,
    combined_key_report: KeyReport,
    market_status: Option<wire::MarketStatus>,
    full_subscribed_keys: usize,
    full_data: Option<FullHealthData>,
    oldest_last_trade_ms: Option<i64>,
    close_price_coverage: usize,
    ltpc_connected: bool,
    full_connected: bool,
}

impl HealthCapture {
    pub(super) fn into_json(self, now: i64, settings: &Settings) -> Value {
        let mut ltpc = self.ltpc_metrics.json();
        ltpc["fresh_keys"] = json!(self.ltpc_fresh_keys);
        ltpc["key_health"] = self.ltpc_key_report.json(now);
        ltpc["state"] = json!(if self.fallback {
            "rest_fallback"
        } else {
            "streaming"
        });
        let full = match self.full_off {
            Some(reason) => json!({"enabled": false, "state": "off", "reason": reason}),
            None => {
                let data = self
                    .full_data
                    .expect("full_data present when full_off is None");
                let mut full = data.metrics.json();
                let families: Vec<_> = data
                    .families
                    .into_iter()
                    .map(|family| {
                        json!({
                            "underlying_key": family.underlying_key,
                            "options": family.options,
                            "futures": family.futures,
                            "fresh_keys": family.fresh_keys,
                            "spot": family.spot,
                        })
                    })
                    .collect();
                full["enabled"] = json!(true);
                full["key_health"] = data.key_report.json(now);
                full["state"] = json!(if data.full_live {
                    "streaming"
                } else {
                    "rest_fallback"
                });
                full["fresh_keys"] = json!(data.fresh_keys);
                full["held"] = json!(data.held);
                full["chain"] = json!(data.chain);
                full["chain_silent"] = json!(data.chain_silent);
                full["shortlist"] = json!(data.shortlist);
                full["tape"] = json!(data.tape);
                full["families"] = json!(families);
                full["families_reason"] = json!(data.families_reason);
                full
            }
        };
        let market_status = match &self.market_status {
            None => json!({
                "state": "not_reported",
                "basis": "provider_segment_status_never_exchange_calendar_evidence",
            }),
            Some(status) => json!({
                "state": "reported",
                "basis": "provider_segment_status_never_exchange_calendar_evidence",
                "source_ms": status.source,
                "received_at_ms": status.receipt,
                "age_ms": now.checked_sub(status.receipt),
                "segments": status
                    .segments
                    .iter()
                    .map(|(segment, phase)| (segment.clone(), Value::from(phase.as_str())))
                    .collect::<serde_json::Map<_, _>>(),
            }),
        };
        let s = &self.ltpc_metrics;
        json!({"mode":"ltpc","depth_mode":settings.depth_mode,
            "key_health":self.combined_key_report.json(now),
            "market_status":market_status,
            "full_subscribed_keys":self.full_subscribed_keys,"full_fresh_keys":full["fresh_keys"].as_u64().unwrap_or(0),
            "connections":usize::from(self.ltpc_connected)+usize::from(self.full_connected),"connection_limit":settings.max_connections,
            "connected":s.connected,"fallback":self.fallback,"state":if self.fallback {"rest_fallback"} else {"streaming"},
            "last_tick_age_ms":ltpc["last_tick_age_ms"],"last_heartbeat_age_ms":ltpc["last_heartbeat_age_ms"],
            "ticks_total":s.ticks_total,"tick_rate_per_s":ltpc["tick_rate_per_s"],"cached_keys":s.cached_keys,
            "oldest_last_trade_ms":self.oldest_last_trade_ms,
            "close_price_coverage":self.close_price_coverage,
            "reconnects":s.reconnects,"invalid_ltpc":s.invalid,"next_retry_ms":s.next_retry_ms,
            "reason":s.last_error.or_else(||(self.fallback && s.connected_since.is_some_and(|at|now-at>settings.scan_activity_timeout_ms)).then_some("feed_stale_or_no_ltpc")),
            "screening_only":!self.full_live,
            "sockets":{"ltpc":ltpc,"full":full}})
    }
}

/// Why each Full key is wanted, for health and the context view.
#[derive(Default)]
pub(super) struct FullMix {
    pub held: usize,
    pub chain: usize,
    /// The option chain keys socket B was asked to stream.
    pub chain_keys: BTreeSet<String>,
    pub shortlist: usize,
    /// The research tape's watched names the socket carries.
    pub tape: usize,
    pub families: Vec<Selected>,
    pub contracts: Arc<BTreeMap<String, Contract>>,
    /// Why the families do not stream, when they were configured.
    pub families_reason: Option<String>,
    /// The session whose dated master supplied the contracts.
    pub master_session: Option<ExchangeDate>,
    /// Suspended contracts the master listed and the load refused.
    pub suspended_contracts: usize,
}

#[derive(Default)]
pub(crate) struct Cache {
    /// Socket A: the cash universe and index keys, LTPC only.
    pub(super) ltpc: Socket,
    /// Socket B: held, shortlist, option chain and families, Full only.
    pub(super) full: Socket,
    /// Why socket B does not run; `None` while it runs.
    pub full_off: Option<&'static str>,
    pub(super) mix: FullMix,
    pub held: BTreeSet<String>,
    /// Shortlist keys socket B currently carries. Kept separate from
    /// `strategy_keys` so carried shortlist names skip the REST depth read even
    /// when no strategy observation is active.
    pub shortlist_keys: BTreeSet<String>,
    pub strategy_keys: BTreeSet<String>,
    /// Near-the-money contracts an options strategy is called on.
    pub option_strategy_keys: BTreeSet<String>,
    /// The research tape's watched names this socket carries. Their frames are
    /// archived as evidence; the book acts only on the shortlist.
    pub tape_keys: BTreeSet<String>,
    pub depth_updates: DepthUpdates,
    /// Pushed Full receipts the feed accepted, in arrival order.
    pub archive: PushArchive,
    /// Cash screening keys; index-only points must not mask a cash data gap.
    pub screening_keys: BTreeSet<String>,
    /// The provider's own segment phases from the last accepted status frame on
    /// either socket. Cleared on a reconnect, so a guard reads only what the
    /// live connection reported and never a stale claim.
    pub market_status: Option<wire::MarketStatus>,
    /// Configured index keys on socket A, named as a family of their own.
    pub index_keys: BTreeSet<String>,
    // Notify the book writer after a decoded batch or connection transition.
    pub controller_notify: Option<super::super::controller_events::Notify>,
}

impl Cache {
    /// Take the pushed receipts waiting for the book writer.
    pub fn take_archive(&mut self) -> (Vec<String>, u64) {
        let archive = std::mem::take(&mut self.archive);
        (archive.pending.into_iter().collect(), archive.dropped)
    }

    pub(super) fn socket(&mut self, mode: SocketMode) -> &mut Socket {
        match mode {
            SocketMode::Ltpc => &mut self.ltpc,
            SocketMode::Full => &mut self.full,
        }
    }

    /// Queue depth for the book and say which side needed it. A key nobody
    /// acts on returns `None` and is never archived. A tape key is archived
    /// as shortlist evidence but never queued for the book, which holds no
    /// position or prospect in it.
    pub fn queue_depth(&mut self, key: &str, point: &Point) -> Option<DepthClass> {
        if self.held.contains(key) {
            self.queue_held(key.to_owned(), point.clone());
            Some(DepthClass::Held)
        } else if self.strategy_keys.contains(key) {
            self.depth_updates
                .prospects
                .insert(key.to_owned(), point.clone());
            Some(DepthClass::Shortlist)
        } else if self.option_strategy_keys.contains(key) {
            self.depth_updates
                .chain
                .insert(key.to_owned(), point.clone());
            Some(DepthClass::Chain)
        } else if self.tape_keys.contains(key) {
            Some(DepthClass::Shortlist)
        } else {
            None
        }
    }

    pub fn queue_held(&mut self, key: String, point: Point) {
        if self.depth_updates.held.len() == HELD_QUEUE_LIMIT {
            self.depth_updates.held.pop_front();
            self.depth_updates.held_dropped = self.depth_updates.held_dropped.saturating_add(1);
        }
        self.depth_updates.held.push_back((key, point));
    }

    /// Socket A cannot supply screening prices; REST takes the universe.
    pub fn fallback(&self, now: i64, settings: &Settings) -> bool {
        !self.ltpc.live(now, settings.scan_activity_timeout_ms)
            || self.ltpc.points.is_empty()
            || (!self.screening_keys.is_empty()
                && !self
                    .ltpc
                    .points
                    .keys()
                    .any(|key| self.screening_keys.contains(key)))
    }

    /// Socket B streams depth; while it does not, its keys use REST.
    pub fn full_live(&self, now: i64, settings: &Settings) -> bool {
        self.full_off.is_none() && self.full.live(now, settings.scan_activity_timeout_ms)
    }

    /// The group a key is streamed for, so health can say which family went
    /// quiet without listing every key. `in_screening` avoids a B-tree lookup
    /// when the caller already merged `screening_keys` in sorted order.
    fn family(&self, key: &str, in_screening: Option<bool>) -> Cow<'static, str> {
        if !self.held.is_empty() && self.held.contains(key) {
            Cow::Borrowed("held")
        } else if !self.mix.chain_keys.is_empty() && self.mix.chain_keys.contains(key) {
            Cow::Borrowed("chain")
        } else if (!self.shortlist_keys.is_empty() && self.shortlist_keys.contains(key))
            || (!self.strategy_keys.is_empty() && self.strategy_keys.contains(key))
            || (!self.tape_keys.is_empty() && self.tape_keys.contains(key))
        {
            // A tape key is the ranking's own evidence for the same candidate
            // set, so it counts under the shortlist family a reader knows.
            Cow::Borrowed("shortlist")
        } else if in_screening.unwrap_or_else(|| self.screening_keys.contains(key)) {
            Cow::Borrowed("universe")
        } else if !self.index_keys.is_empty() && self.index_keys.contains(key) {
            Cow::Borrowed("index")
        } else if let Some(family) = self.mix.families.iter().find(|family| {
            family
                .futures
                .iter()
                .chain(&family.options)
                .any(|streamed| streamed == key)
        }) {
            Cow::Owned(format!("derivatives:{}", family.underlying))
        } else {
            Cow::Borrowed("other")
        }
    }

    /// Classify one point's freshness against the executable bound.
    fn point_state(point: Option<&Point>, now: i64, subscribed_at: i64) -> (KeyState, i64) {
        match point {
            None => (KeyState::Silent, subscribed_at),
            Some(point) => match now.checked_sub(point.receipt) {
                Some(age) if (0..=MAX_FINANCIAL_AGE_MS).contains(&age) => {
                    (KeyState::Live, point.receipt)
                }
                _ => (KeyState::Stale, point.receipt),
            },
        }
    }

    /// Build LTPC, Full, and combined key reports in a single linear merge pass
    /// over sorted `BTreeMap`/`BTreeSet`s, avoiding per-key B-tree searches.
    fn key_reports(&self, now: i64) -> (KeyReport, KeyReport, KeyReport) {
        let mut ltpc_report = KeyReport::default();
        let mut full_report = KeyReport::default();
        let mut combined = KeyReport::default();
        let mut ltpc_points = self.ltpc.points.iter().peekable();
        let mut screening = self.screening_keys.iter().peekable();
        let has_full = !self.full.keys.is_empty();
        for (key, subscribed_at) in &self.ltpc.keys {
            while ltpc_points.peek().is_some_and(|(pk, _)| *pk < key) {
                ltpc_points.next();
            }
            let point = ltpc_points
                .peek()
                .filter(|(pk, _)| *pk == key)
                .map(|(_, p)| *p);
            while screening.peek().is_some_and(|sk| *sk < key) {
                screening.next();
            }
            let in_screening = screening.peek().is_some_and(|sk| *sk == key);
            let ltpc_state = Self::point_state(point, now, *subscribed_at);
            let family = self.family(key, Some(in_screening));
            ltpc_report.record(key, ltpc_state.0, ltpc_state.1, &family);
            let best = if has_full && let Some(full_sub) = self.full.keys.get(key) {
                let full_state = Self::point_state(self.full.points.get(key), now, *full_sub);
                if full_state.0 < ltpc_state.0 {
                    full_state
                } else {
                    ltpc_state
                }
            } else {
                ltpc_state
            };
            combined.record(key, best.0, best.1, &family);
        }
        let mut full_points = self.full.points.iter().peekable();
        for (key, subscribed_at) in &self.full.keys {
            while full_points.peek().is_some_and(|(pk, _)| *pk < key) {
                full_points.next();
            }
            let point = full_points
                .peek()
                .filter(|(pk, _)| *pk == key)
                .map(|(_, p)| *p);
            let full_state = Self::point_state(point, now, *subscribed_at);
            let family = self.family(key, None);
            full_report.record(key, full_state.0, full_state.1, &family);
            if !self.ltpc.keys.contains_key(key) {
                combined.record(key, full_state.0, full_state.1, &family);
            }
        }
        (ltpc_report, full_report, combined)
    }

    fn fresh_touch(&self, key: &str, now: i64) -> bool {
        self.full.points.get(key).is_some_and(|point| {
            point.depth.as_ref().is_some_and(|depth| {
                depth.touch.is_some() && depth.fresh(now, MAX_FINANCIAL_AGE_MS)
            })
        })
    }

    /// Chain keys socket B has not touched inside the executable bound. A
    /// strike that never ticks is silent on its own: it does not make the
    /// whole chain a REST chain while the socket is alive.
    pub fn silent_chain(&self, now: i64) -> Vec<String> {
        self.mix
            .chain_keys
            .iter()
            .filter(|key| !self.fresh_touch(key, now))
            .cloned()
            .collect()
    }

    fn silent_chain_count(&self, now: i64) -> usize {
        self.mix
            .chain_keys
            .iter()
            .filter(|key| !self.fresh_touch(key, now))
            .count()
    }

    pub(super) fn capture_health(&self, now: i64, settings: &Settings) -> HealthCapture {
        let fallback = self.fallback(now, settings);
        let full_live = self.full_live(now, settings);
        let mut ltpc_fresh_keys = 0usize;
        let mut oldest_last_trade_ms: Option<i64> = None;
        let mut close_price_coverage = 0usize;
        for point in self.ltpc.points.values() {
            if now
                .checked_sub(point.receipt)
                .is_some_and(|age| (0..settings.telemetry_window_ms).contains(&age))
            {
                ltpc_fresh_keys += 1;
            }
            if point.last_trade > 0 {
                oldest_last_trade_ms = Some(
                    oldest_last_trade_ms.map_or(point.last_trade, |m| m.min(point.last_trade)),
                );
            }
            if point.prior_close.is_some() {
                close_price_coverage += 1;
            }
        }
        let (ltpc_key_report, full_key_report, combined_key_report) = self.key_reports(now);
        let full_data = self.full_off.is_none().then(|| {
            let families = self
                .mix
                .families
                .iter()
                .map(|family| {
                    let fresh = family
                        .futures
                        .iter()
                        .chain(&family.options)
                        .filter(|key| self.fresh_touch(key, now))
                        .count();
                    FamilyHealth {
                        underlying_key: family.underlying.clone(),
                        options: family.options.len(),
                        futures: family.futures.len(),
                        fresh_keys: fresh,
                        spot: family.spot,
                    }
                })
                .collect();
            let fresh_keys = self
                .full
                .points
                .keys()
                .filter(|key| self.fresh_touch(key, now))
                .count();
            FullHealthData {
                metrics: self.full.metrics(now, settings),
                key_report: full_key_report,
                full_live,
                fresh_keys,
                held: self.mix.held,
                chain: self.mix.chain,
                chain_silent: self.silent_chain_count(now),
                shortlist: self.mix.shortlist,
                tape: self.mix.tape,
                families,
                families_reason: self.mix.families_reason.clone(),
            }
        });
        HealthCapture {
            fallback,
            full_live,
            full_off: self.full_off,
            ltpc_metrics: self.ltpc.metrics(now, settings),
            ltpc_fresh_keys,
            ltpc_key_report,
            combined_key_report,
            market_status: self.market_status.clone(),
            full_subscribed_keys: self.full.subscribed(),
            full_data,
            oldest_last_trade_ms,
            close_price_coverage,
            ltpc_connected: self.ltpc.connected,
            full_connected: self.full.connected,
        }
    }

    #[cfg(test)]
    pub fn health(&self, now: i64, settings: &Settings) -> Value {
        self.capture_health(now, settings).into_json(now, settings)
    }
}
