//! One socket's loop: connect, subscribe its mode, read frames, reconnect
//! with backoff. A failure touches only this socket's state.
use super::archive;
use super::cache::DepthClass;
use super::families::Families;
use super::*;

/// How often the Full socket re-centres the option windows on the spot.
const FAMILY_SELECT_MS: i64 = 1_000;

/// What the book asks socket B to carry. `generation` moves on every change.
#[derive(Default)]
pub(super) struct Wanted {
    pub demand: FullDemand,
    pub generation: u64,
}

/// Socket B's moving key set.
pub(super) struct Dynamic {
    pub wanted: Arc<Mutex<Wanted>>,
    pub families: Option<Families>,
    pub generation: Option<u64>,
    pub selected_at: i64,
}

pub(super) struct Link {
    pub mode: SocketMode,
    /// Socket A: the fixed keys subscribed on every connect.
    pub keys: Vec<String>,
    /// Socket B: reconciled toward the book's demand on every step.
    pub dynamic: Option<Dynamic>,
    /// Keys subscribed on the open socket.
    pub current: BTreeSet<String>,
    /// Socket B: held, shortlist and tape keys as of the last reconcile. Their
    /// archive rows are rendered before the cache lock is taken.
    pub archived: BTreeSet<String>,
    pub revision: Option<String>,
    pub token_checked: i64,
    pub retry_ms: i64,
    pub settings: Settings,
    pub cache: Arc<Mutex<Cache>>,
}

impl Link {
    pub fn failure(&mut self, transport: &mut impl Transport, now: i64, reason: &'static str) {
        transport.close();
        if let Ok(mut cache) = self.cache.lock() {
            let socket = cache.socket(self.mode);
            // A connection that stayed up for the whole backoff ceiling was
            // healthy even if none of its keys ticked, so its drop starts the
            // backoff again. Each reconnect still reserves the read journal.
            if socket.connected
                && socket.connected_since.is_some_and(|since| {
                    now.saturating_sub(since) >= self.settings.reconnect_max_ms
                })
            {
                self.retry_ms = self.settings.reconnect_initial_ms;
            }
            socket.connected = false;
            socket.keys.clear();
            socket.last_error = Some(reason);
            socket.next_retry = now.saturating_add(self.retry_ms);
            socket.reconnects = socket.reconnects.saturating_add(1);
            if self.mode == SocketMode::Full {
                cache.depth_updates.prospects.clear();
                cache.depth_updates.chain.clear();
                cache.depth_updates.reconnected = true;
            }
            // A segment phase belongs to the connection that reported it. A
            // guard never acts on a claim from a socket that has gone away.
            cache.market_status = None;
            if let Some(notify) = &cache.controller_notify {
                notify.signal(super::super::controller_events::Event::FeedState);
            }
        }
        self.retry_ms = self
            .retry_ms
            .saturating_mul(2)
            .min(self.settings.reconnect_max_ms);
    }

    pub fn step(&mut self, transport: &mut impl Transport, now: i64) -> bool {
        if self.cache.lock().ok().is_some_and(|mut c| {
            let socket = c.socket(self.mode);
            !socket.connected && now < socket.next_retry
        }) {
            return false;
        }
        if now - self.token_checked >= self.settings.token_check_ms || self.revision.is_none() {
            self.token_checked = now;
            match transport.revision() {
                Ok(revision) => {
                    if self.revision.as_ref().is_some_and(|old| old != &revision) {
                        // A rotated token is not a fault: it leaves the backoff
                        // where it was.
                        let retry_ms = self.retry_ms;
                        self.failure(transport, now, "feed_token_refreshed_resubscribe");
                        self.retry_ms = retry_ms;
                        if let Ok(mut cache) = self.cache.lock() {
                            cache.socket(self.mode).next_retry = now;
                        }
                    }
                    self.revision = Some(revision);
                }
                Err(reason) => {
                    self.failure(transport, now, reason);
                    return false;
                }
            }
        }
        let (connected, next_retry) = match self.cache.lock() {
            Ok(mut c) => {
                let socket = c.socket(self.mode);
                (socket.connected, socket.next_retry)
            }
            Err(_) => return false,
        };
        if !connected {
            if now < next_retry {
                return false;
            }
            match transport.connect(self.mode.wire(), &self.keys) {
                Ok(()) => {
                    self.current = self.keys.iter().cloned().collect();
                    if let Some(dynamic) = &mut self.dynamic {
                        dynamic.generation = None;
                    }
                    if let Ok(mut c) = self.cache.lock() {
                        let socket = c.socket(self.mode);
                        socket.connected = true;
                        socket.keys = self.current.iter().map(|key| (key.clone(), now)).collect();
                        socket.connected_since = Some(now);
                        socket.last_activity = Some(now);
                        socket.last_tick = None;
                        socket.points.clear();
                    }
                }
                Err(reason) => {
                    self.failure(transport, now, reason);
                    return false;
                }
            }
        }
        if let Err(reason) = self.reconcile(transport, now) {
            self.failure(transport, now, reason);
            return false;
        }
        // Receipt is sampled once by the worker immediately after the full frame.
        let received = match transport.poll() {
            Ok(Poll::Data(bytes, receipt)) => {
                self.ingest(transport, &bytes, receipt);
                true
            }
            Ok(Poll::Heartbeat) => {
                if let Ok(mut c) = self.cache.lock() {
                    c.socket(self.mode).last_activity = Some(now);
                }
                true
            }
            Ok(Poll::Idle) => false,
            Err(reason) => {
                self.failure(transport, now, reason);
                return false;
            }
        };
        let expired = self.cache.lock().ok().is_some_and(|mut c| {
            c.socket(self.mode)
                .last_activity
                .is_some_and(|at| now - at > self.settings.heartbeat_timeout_ms)
        });
        if expired {
            self.failure(transport, now, "feed_heartbeat_timeout");
        }
        received
    }

    /// Move socket B toward the book's demand plus the family windows.
    fn reconcile(
        &mut self,
        transport: &mut impl Transport,
        now: i64,
    ) -> std::result::Result<(), &'static str> {
        let Some(dynamic) = &mut self.dynamic else {
            return Ok(());
        };
        let families_due = dynamic.families.is_some()
            && now.saturating_sub(dynamic.selected_at) >= FAMILY_SELECT_MS;
        let (mut demand, generation) = {
            let wanted = dynamic
                .wanted
                .lock()
                .map_err(|_| "feed_promotions_unavailable")?;
            if dynamic.generation == Some(wanted.generation) && !families_due {
                return Ok(());
            }
            (wanted.demand.clone(), wanted.generation)
        };
        let mut selected = Vec::new();
        if let Some(families) = &mut dynamic.families {
            let spots: BTreeMap<String, nivra_core::finance::Price> = {
                let cache = self.cache.lock().map_err(|_| "feed_cache_unavailable")?;
                self.settings
                    .derivatives
                    .underlyings
                    .iter()
                    .filter_map(|key| {
                        cache
                            .ltpc
                            .points
                            .get(key)
                            .map(|point| (key.clone(), point.price))
                    })
                    .collect()
            };
            selected = families.select(&spots);
            dynamic.selected_at = now;
            demand.families = selected
                .iter()
                .flat_map(|family| family.futures.iter().chain(&family.options).cloned())
                .collect();
        }
        let plan = full_plan(&demand)?;
        for (method, keys) in changes(&self.current, &plan.keys) {
            transport.subscription(method, self.mode.wire(), &keys)?;
        }
        dynamic.generation = Some(generation);
        self.archived = demand
            .held
            .iter()
            .chain(&plan.shortlist)
            .chain(&plan.tape)
            .cloned()
            .collect();
        self.current = plan.keys;
        let mut cache = self.cache.lock().map_err(|_| "feed_cache_unavailable")?;
        let current = &self.current;
        cache.full.points.retain(|key, _| current.contains(key));
        cache.full.keys.retain(|key, _| current.contains(key));
        for key in current {
            cache.full.keys.entry(key.clone()).or_insert(now);
        }
        cache.mix.held = demand.held.len();
        cache.mix.chain = demand.chain.len();
        cache.mix.chain_keys = demand.chain.iter().cloned().collect();
        cache.mix.shortlist = plan.shortlist.len();
        cache.shortlist_keys = plan.shortlist;
        cache.mix.tape = plan.tape.len();
        cache.tape_keys = plan.tape;
        if dynamic.families.is_some() {
            cache.mix.families = selected;
        }
        Ok(())
    }

    pub fn ingest(&mut self, transport: &mut impl Transport, bytes: &[u8], receipt: i64) {
        // Frames are stamped in the order this process read them. Both sockets
        // draw from one counter, so a key they share still orders.
        static FRAME_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let sequence = FRAME_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        match decode(
            bytes,
            receipt,
            self.settings.source_clock_skew_ms,
            &self.current,
        ) {
            Ok(decoded) => {
                let Decoded {
                    points,
                    invalid,
                    market_status,
                } = decoded.sequenced(sequence);
                // Render the rows the archive may keep before taking the lock,
                // which then only picks the accepted ones. A key promoted since
                // the last reconcile renders under the lock instead.
                let mut rendered = points
                    .iter()
                    .map(|(key, point)| {
                        (self.mode == SocketMode::Full
                            && point.depth.is_some()
                            && self.archived.contains(key))
                        .then(|| archive::render(key, point))
                    })
                    .collect::<Vec<_>>()
                    .into_iter();
                if let Ok(mut c) = self.cache.lock() {
                    // A status frame carries no prices, so this applies before
                    // the empty-points return below.
                    if let Some(status) = market_status {
                        c.market_status = Some(status);
                    }
                    let socket = c.socket(self.mode);
                    socket.last_activity = Some(receipt);
                    socket.invalid = socket.invalid.saturating_add(invalid);
                    if points.is_empty() {
                        return;
                    }
                    let mut accepted = 0;
                    let mut depth_changed = false;
                    // The archive keeps only the receipts someone acts on: the
                    // chain is already option evidence, and families are
                    // context that never reaches the book.
                    let mut pushed_held = Vec::new();
                    let mut pushed_shortlist = Vec::new();
                    for (key, mut point) in points {
                        let row = rendered.next().flatten();
                        if self.mode == SocketMode::Ltpc {
                            point.depth = None;
                        }
                        let socket = c.socket(self.mode);
                        // A delayed frame never replaces newer price evidence;
                        // frames that share a millisecond stay in arrival order.
                        if receipt - point.source > self.settings.stale_age_ms
                            || socket
                                .points
                                .get(&key)
                                .is_some_and(|old| !point.clock().replaces(old.clock()))
                        {
                            continue;
                        }
                        accepted += 1;
                        let class = if point.depth.is_some() {
                            let class = c.queue_depth(&key, &point);
                            // A tape frame is evidence the book stages on its
                            // next pass: it never signals the writer the way a
                            // held or shortlist frame does (#53).
                            depth_changed |= match class {
                                Some(DepthClass::Held) => true,
                                Some(DepthClass::Shortlist) => c.strategy_keys.contains(&key),
                                Some(DepthClass::Chain) => true,
                                None => false,
                            };
                            class
                        } else {
                            point.depth = c
                                .socket(self.mode)
                                .points
                                .get_mut(&key)
                                .and_then(|prior| prior.depth.take());
                            None
                        };
                        let pushed = match class {
                            _ if self.mode != SocketMode::Full => None,
                            Some(DepthClass::Held) => Some(&mut pushed_held),
                            Some(DepthClass::Shortlist) => Some(&mut pushed_shortlist),
                            Some(DepthClass::Chain) | None => None,
                        };
                        if let Some(pushed) = pushed {
                            pushed.push(row.unwrap_or_else(|| archive::render(&key, &point)));
                        }
                        c.socket(self.mode).points.insert(key, point);
                    }
                    if self.mode == SocketMode::Full {
                        for (purpose, rows) in [
                            (archive::Purpose::Held, pushed_held),
                            (archive::Purpose::Shortlist, pushed_shortlist),
                        ] {
                            if rows.is_empty() {
                                continue;
                            }
                            let envelope = rows
                                .iter()
                                .map(|row| row.as_deref().ok())
                                .collect::<Option<Vec<_>>>()
                                .and_then(|rows| archive::envelope(purpose, receipt, &rows).ok());
                            match envelope {
                                Some(envelope) => c.archive.push(envelope),
                                None => {
                                    c.archive.dropped = c.archive.dropped.saturating_add(
                                        u64::try_from(rows.len()).unwrap_or(u64::MAX),
                                    );
                                }
                            }
                        }
                    }
                    if accepted > 0 {
                        let window = self.settings.telemetry_window_ms;
                        let socket = c.socket(self.mode);
                        socket.record_ticks(receipt, accepted, window);
                        let first = socket.last_tick.is_none();
                        socket.last_tick = Some(receipt);
                        socket.last_error = None;
                        self.retry_ms = self.settings.reconnect_initial_ms;
                        if let Some(notify) = &c.controller_notify {
                            use super::super::controller_events::Event;
                            if first {
                                notify.signal(Event::FeedState);
                            }
                            if depth_changed {
                                notify.signal(Event::Feed);
                            }
                        }
                    }
                }
            }
            Err(reason) => self.failure(transport, receipt, reason),
        }
    }
}

// Count sockets through asynchronous teardown, including an in-flight authorize
// or TLS handshake. A replacement can never exceed the configured 1–2 slots.
static FEED_SLOTS: AtomicUsize = AtomicUsize::new(0);
pub(super) struct ConnectionPermit;
impl ConnectionPermit {
    pub fn acquire(limit: usize) -> Result<Self> {
        FEED_SLOTS
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < limit.min(2)).then_some(n + 1)
            })
            .map_err(|_| "feed_connection_budget_busy")?;
        Ok(Self)
    }
}
impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        FEED_SLOTS.fetch_sub(1, Ordering::AcqRel);
    }
}
