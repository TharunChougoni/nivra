//! What both sockets share with the book writer.
use super::families::{Contract, Selected};
use super::*;
use nivra_core::time::ExchangeDate;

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
        self.families.entry(family.to_owned()).or_default()[state.slot()] += 1;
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
            "keys": self.keys.len(),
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
pub(super) struct Cache {
    /// Socket A: the cash universe and index keys, LTPC only.
    pub ltpc: Socket,
    /// Socket B: held, shortlist, option chain and families, Full only.
    pub full: Socket,
    /// Why socket B does not run; `None` while it runs.
    pub full_off: Option<&'static str>,
    pub mix: FullMix,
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

    pub fn socket(&mut self, mode: SocketMode) -> &mut Socket {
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
    /// quiet without listing every key.
    fn family(&self, key: &str) -> String {
        if self.held.contains(key) {
            "held".into()
        } else if self.mix.chain_keys.contains(key) {
            "chain".into()
        } else if self.shortlist_keys.contains(key)
            || self.strategy_keys.contains(key)
            || self.tape_keys.contains(key)
        {
            // A tape key is the ranking's own evidence for the same candidate
            // set, so it counts under the shortlist family a reader knows.
            "shortlist".into()
        } else if self.screening_keys.contains(key) {
            "universe".into()
        } else if self.index_keys.contains(key) {
            "index".into()
        } else if let Some(family) = self.mix.families.iter().find(|family| {
            family
                .futures
                .iter()
                .chain(&family.options)
                .any(|streamed| streamed == key)
        }) {
            format!("derivatives:{}", family.underlying)
        } else {
            "other".into()
        }
    }

    /// A subscribed key with no tick at all is silent; one whose last tick is
    /// older than the executable bound is stale. Both are counted with the
    /// moment the state began.
    fn key_state(
        &self,
        socket: &Socket,
        key: &str,
        now: i64,
        subscribed_at: i64,
    ) -> (KeyState, i64) {
        match socket.points.get(key) {
            None => (KeyState::Silent, subscribed_at),
            Some(point) => match now.checked_sub(point.receipt) {
                Some(age) if (0..=MAX_FINANCIAL_AGE_MS).contains(&age) => {
                    (KeyState::Live, point.receipt)
                }
                _ => (KeyState::Stale, point.receipt),
            },
        }
    }

    fn socket_key_report(&self, socket: &Socket, now: i64) -> KeyReport {
        let mut report = KeyReport::default();
        for (key, subscribed_at) in &socket.keys {
            let (state, at) = self.key_state(socket, key, now, *subscribed_at);
            report.record(key, state, at, &self.family(key));
        }
        report
    }

    /// Both sockets in one report: a key streamed on either counts once, with
    /// the freshest state it reached.
    fn key_report(&self, now: i64) -> KeyReport {
        let mut best = BTreeMap::<&str, (KeyState, i64)>::new();
        for socket in [&self.ltpc, &self.full] {
            for (key, subscribed_at) in &socket.keys {
                let state = self.key_state(socket, key, now, *subscribed_at);
                best.entry(key.as_str())
                    .and_modify(|held| {
                        if state.0 < held.0 {
                            *held = state;
                        }
                    })
                    .or_insert(state);
            }
        }
        let mut report = KeyReport::default();
        for (key, (state, at)) in best {
            report.record(key, state, at, &self.family(key));
        }
        report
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
        full["key_health"] = self.socket_key_report(&self.full, now).json(now);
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
        full["tape"] = json!(self.mix.tape);
        full["families"] = json!(families);
        full["families_reason"] = json!(self.mix.families_reason);
        full
    }

    /// The provider's own segment phases. `basis` names their role in the same
    /// report, because this is an operational signal and never exchange
    /// calendar evidence: it cannot add, remove or move a holiday.
    fn market_status_json(&self, now: i64) -> Value {
        let Some(status) = &self.market_status else {
            return json!({
                "state": "not_reported",
                "basis": "provider_segment_status_never_exchange_calendar_evidence",
            });
        };
        json!({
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
        })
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
        ltpc["key_health"] = self.socket_key_report(&self.ltpc, now).json(now);
        ltpc["state"] = json!(if fallback {
            "rest_fallback"
        } else {
            "streaming"
        });
        let full = self.full_json(now, settings);
        let s = &self.ltpc;
        json!({"mode":"ltpc","depth_mode":settings.depth_mode,
            "key_health":self.key_report(now).json(now),
            "market_status":self.market_status_json(now),
            "full_subscribed_keys":self.full.subscribed(),"full_fresh_keys":full["fresh_keys"].as_u64().unwrap_or(0),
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
