//! What both sockets share with the book writer.
use super::families::{Contract, Selected};
use super::*;

/// Prospects can coalesce to the latest receipt. Held depth preserves
/// crosses that would disappear if the book only saw the latest touch.
#[derive(Default)]
pub(in crate::runtime) struct DepthUpdates {
    pub prospects: BTreeMap<String, Point>,
    pub held: VecDeque<(String, Point)>,
    /// Frames dropped because the held queue was full. The newest frames stay:
    /// protection needs the current touch, not the oldest one, and the count
    /// exposes the gap a bounded queue leaves.
    pub held_dropped: usize,
    pub reconnected: bool,
}

pub(super) const HELD_QUEUE_LIMIT: usize = 256;

/// One socket's prices and connection telemetry.
#[derive(Default)]
pub(super) struct Socket {
    pub points: BTreeMap<String, Point>,
    pub connected: bool,
    pub subscribed: usize,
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

impl Socket {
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

    fn json(&self, now: i64, settings: &Settings) -> Value {
        let window_ticks: u64 = self
            .tick_buckets
            .iter()
            .filter(|(at, _)| {
                now.checked_sub(*at)
                    .is_some_and(|age| (0..settings.telemetry_window_ms).contains(&age))
            })
            .map(|(_, count)| count)
            .sum();
        json!({
            "connected": self.connected,
            "keys": self.subscribed,
            "cached_keys": self.points.len(),
            "ticks_total": self.ticks_total,
            "tick_rate_per_s": window_ticks as f64 * 1000.0 / settings.telemetry_window_ms as f64,
            "last_tick_age_ms": self.last_tick.and_then(|at| now.checked_sub(at)),
            "last_heartbeat_age_ms": self.last_activity.and_then(|at| now.checked_sub(at)),
            "reconnects": self.reconnects,
            "invalid": self.invalid,
            "next_retry_ms": self.next_retry,
            "reason": self.last_error,
        })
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
    pub families: Vec<Selected>,
    pub contracts: Arc<BTreeMap<String, Contract>>,
    /// Why the families do not stream, when they were configured.
    pub families_reason: Option<&'static str>,
}

#[derive(Default)]
pub(super) struct Cache {
    /// Socket A: the cash universe and index keys, LTPC only.
    pub ltpc: Socket,
    /// Socket B: held, shortlist, option chain and families, Full only.
    pub full: Socket,
    /// Why socket B does not run; `None` while it runs.
    pub full_off: Option<&'static str>,
    pub mix: FullMix,
    pub held: BTreeSet<String>,
    pub strategy_keys: BTreeSet<String>,
    pub depth_updates: DepthUpdates,
    /// Cash screening keys; index-only points must not mask a cash data gap.
    pub screening_keys: BTreeSet<String>,
    // Notify the book writer after a decoded batch or connection transition.
    pub controller_notify: Option<super::super::controller_events::Notify>,
}

impl Cache {
    pub fn socket(&mut self, mode: SocketMode) -> &mut Socket {
        match mode {
            SocketMode::Ltpc => &mut self.ltpc,
            SocketMode::Full => &mut self.full,
        }
    }

    pub fn queue_depth(&mut self, key: &str, point: &Point) -> bool {
        if self.held.contains(key) {
            self.queue_held(key.to_owned(), point.clone());
        } else if self.strategy_keys.contains(key) {
            self.depth_updates
                .prospects
                .insert(key.to_owned(), point.clone());
        } else {
            return false;
        }
        true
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

    fn full_json(&self, now: i64, settings: &Settings) -> Value {
        if let Some(reason) = self.full_off {
            return json!({"enabled": false, "state": "off", "reason": reason});
        }
        let mut full = self.full.json(now, settings);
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
                json!({
                    "underlying_key": family.underlying,
                    "options": family.options.len(),
                    "futures": family.futures.len(),
                    "fresh_keys": fresh,
                    "spot": family.spot,
                })
            })
            .collect::<Vec<_>>();
        full["enabled"] = json!(true);
        full["state"] = json!(if self.full_live(now, settings) {
            "streaming"
        } else {
            "rest_fallback"
        });
        full["fresh_keys"] = json!(
            self.full
                .points
                .keys()
                .filter(|key| self.fresh_touch(key, now))
                .count()
        );
        full["held"] = json!(self.mix.held);
        full["chain"] = json!(self.mix.chain);
        full["chain_silent"] = json!(self.silent_chain(now).len());
        full["shortlist"] = json!(self.mix.shortlist);
        full["families"] = json!(families);
        full["families_reason"] = json!(self.mix.families_reason);
        full
    }

    pub fn health(&self, now: i64, settings: &Settings) -> Value {
        let fallback = self.fallback(now, settings);
        let mut ltpc = self.ltpc.json(now, settings);
        ltpc["fresh_keys"] = json!(
            self.ltpc
                .points
                .values()
                .filter(|point| {
                    now.checked_sub(point.receipt)
                        .is_some_and(|age| (0..settings.telemetry_window_ms).contains(&age))
                })
                .count()
        );
        ltpc["state"] = json!(if fallback {
            "rest_fallback"
        } else {
            "streaming"
        });
        let full = self.full_json(now, settings);
        let s = &self.ltpc;
        json!({"mode":"ltpc","depth_mode":settings.depth_mode,
            "full_subscribed_keys":self.full.subscribed,"full_fresh_keys":full["fresh_keys"].as_u64().unwrap_or(0),
            "connections":usize::from(self.ltpc.connected)+usize::from(self.full.connected),"connection_limit":settings.max_connections,
            "connected":s.connected,"fallback":fallback,"state":if fallback {"rest_fallback"} else {"streaming"},
            "last_tick_age_ms":ltpc["last_tick_age_ms"],"last_heartbeat_age_ms":ltpc["last_heartbeat_age_ms"],
            "ticks_total":s.ticks_total,"tick_rate_per_s":ltpc["tick_rate_per_s"],"cached_keys":s.points.len(),
            "oldest_last_trade_ms":s.points.values().filter_map(|p|(p.last_trade>0).then_some(p.last_trade)).min(),
            "close_price_coverage":s.points.values().filter(|p|p.prior_close.is_some()).count(),
            "reconnects":s.reconnects,"invalid_ltpc":s.invalid,"next_retry_ms":s.next_retry,
            "reason":s.last_error.or_else(||(fallback && s.connected_since.is_some_and(|at|now-at>settings.scan_activity_timeout_ms)).then_some("feed_stale_or_no_ltpc")),
            "screening_only":!self.full_live(now, settings),
            "sockets":{"ltpc":ltpc,"full":full}})
    }
}
