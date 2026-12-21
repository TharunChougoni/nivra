//! In-session market reads, scanning, ranking and depth reads.
use super::*;

use super::latency::Stage;
use super::quotes::ReadKind;
use super::rank_worker::{RankRequest, RankResult};
use crate::runtime::controller_events::{Event as ControllerEvent, Events};

/// Minimum interval between proactive REST protection reads for quiet holdings.
/// At 1.65 s (<=1,090 reads/30 min) held protection refreshes before the 2 s
/// `MAX_FINANCIAL_AGE_MS` ceiling while staying safely inside Upstox's
/// 1,800 reads/30 min shared cap alongside scanner, depth and options reads.
const HELD_POLL_MS: i64 = 1650;
/// Proactively refresh held positions over REST once any holding's last mark or
/// pushed quote reaches this age, leaving ~650 ms headroom for poll cadence and
/// REST round-trip latency before `MAX_FINANCIAL_AGE_MS` (2000 ms).
const HELD_REFRESH_LEAD_MS: i64 = 1350;
/// The Nifty chain read when socket B is unavailable (<=360 reads/30 min).
const OPTION_CHAIN_POLL_MS: i64 = 5000;
/// The Nifty chain backfill read while socket B is live and only silent
/// far-OTM strikes need REST coverage (<=120 reads/30 min).
const OPTION_CHAIN_SILENT_POLL_MS: i64 = 15_000;

impl Controller {
    pub(super) fn feed_settings(&self) -> Option<&market_feed::Settings> {
        self.event_config
            .as_ref()?
            .discovery
            .as_ref()?
            .market_feed
            .as_ref()
            .filter(|settings| settings.mode == market_feed::Mode::Ltpc)
    }

    fn scan_interval(&self) -> i64 {
        if let Some(settings) = self.feed_settings() {
            if self.feed_fallback_seen || self.feed_health["fallback"] == true {
                settings.fallback_poll_ms
            } else {
                // Every name streams; REST walks the universe for metadata only.
                settings.metadata_walk_ms(
                    self.universe.as_ref().map_or(0, |u| u.instruments.len()),
                    settings.rest_batch_size,
                )
            }
        } else {
            self.event_config
                .as_ref()
                .and_then(|cfg| cfg.discovery.as_ref())
                .and_then(|d| d.scan_interval_ms)
                .unwrap_or(8000)
        }
    }

    pub(super) fn rank_interval(&self) -> i64 {
        self.feed_settings()
            .map_or_else(|| self.scan_interval(), |s| s.tick_ms)
    }

    fn feed_retry_deadline(&self) -> Option<i64> {
        if self.feed_health["connected"] != false {
            return None;
        }
        self.feed_health["next_retry_ms"]
            .as_i64()
            .filter(|&at| at > self.checked_feed_retry)
    }

    pub(super) fn trade_wait(&self, now: i64) -> Option<Duration> {
        let mut at = None;
        let mut include = |eligible, last: i64, interval: i64| {
            if eligible {
                let deadline = last.saturating_add(interval);
                at = Some(at.map_or(deadline, |a: i64| a.min(deadline)));
            }
        };
        if let Some(at) = self.next_protection_deadline(now) {
            include(true, at, 0);
        }
        if !self.p.halted && self.universe.is_some() {
            include(
                !self.quote_reads.pending(ReadKind::Scanner {
                    metadata_only: false,
                }),
                self.last_scan,
                self.scan_interval(),
            );
            let option_poll_ms = if self.feed_full_live {
                if self.near_atm_option_stale(now) {
                    OPTION_CHAIN_POLL_MS
                } else {
                    OPTION_CHAIN_SILENT_POLL_MS
                }
            } else {
                OPTION_CHAIN_POLL_MS
            };
            include(
                !self.option_instruments.is_empty()
                    && (!self.feed_full_live
                        || !self.feed_chain_silent.is_empty()
                        || self.near_atm_option_stale(now))
                    && !self.quote_reads.pending(ReadKind::Options),
                self.last_option_read,
                option_poll_ms,
            );
            include(true, self.last_rank, self.rank_interval());
            if let Some(promotion_at) = self.strategy_promotion_at(now) {
                include(true, promotion_at, 0);
            }
            if let Some(settings) = self.feed_settings() {
                if let Some(at) = self.feed_retry_deadline() {
                    include(true, at, 0);
                }
                include(
                    !self.quote_reads.pending(ReadKind::Depth) && self.depth_rest_wanted(now),
                    self.last_depth,
                    settings.depth_poll_ms,
                );
            }
        }
        let reads = at.map(|at| Duration::from_millis(at.saturating_sub(now).max(0) as u64));
        let workers = self
            .runs
            .values()
            .filter(|run| (!self.p.halted && self.universe.is_some()) || run.has_call())
            .map(|run| run.time_until_due(now));
        reads.into_iter().chain(workers).min()
    }

    pub(super) fn service_strategy_reply(&mut self, now: i64, changed: bool) -> Result<()> {
        self.commit_pushed_depth()?;
        self.commit_protection()?;
        self.protection_read(now)?;
        let buy_gate = self.buy_gate();
        for run in self.runs.values_mut() {
            run.refresh_choice(&self.db, &self.config, now, changed)?;
            run.poll(
                &mut self.db,
                &self.config,
                &mut self.p,
                &mut self.scan,
                &millis,
                buy_gate,
            )?;
        }
        let minute = nivra_core::time::ist_minute(now);
        self.advance_options_authority(minute, now)?;
        Ok(())
    }

    /// The fast trading path: held protection and pushed depth first, then
    /// strategy replies, completed reads and a due observation. It never
    /// waits on the universe rank, which runs on its own worker, and costs
    /// little when nothing arrived, so the controller runs it again between
    /// the slow phases of a pass: a pushed frame for a held, shortlisted or
    /// chain key reaches its strategy within one phase instead of one whole
    /// pass.
    pub(super) fn fast_trade(&mut self, now: i64, events: &Events) -> Result<()> {
        let started = std::time::Instant::now();
        let traded = self.fast_trade_once(now, events);
        self.latency.record(Stage::FastTrade, started.elapsed());
        traded
    }

    fn fast_trade_once(&mut self, now: i64, events: &Events) -> Result<()> {
        self.service_strategy_reply(now, events.contains(ControllerEvent::Choice))?;
        self.commit_market_reads()?;
        // A feed state change may move socket demand: the rank pass
        // reconciles it before anything observes.
        if self.p.halted || self.universe.is_none() || events.contains(ControllerEvent::FeedState) {
            return Ok(());
        }
        if let Some(run) = self.runs.get(&SleeveId::CashIntraday)
            && !self.strategy_inputs.selected_for(run.desired_id())
        {
            self.reconcile_strategy_inputs(now, false)?;
        }
        self.observe_strategy()?;
        self.observe_options()
    }

    /// Run [`Self::fast_trade`] between slow phases while the session trades.
    pub(super) fn drain_pushed(&mut self) -> Result<()> {
        if self.active && !self.p.closed {
            self.fast_trade(millis(), &Events::default())?;
        }
        Ok(())
    }

    pub(super) fn trade_session(
        &mut self,
        t: Now,
        events: &Events,
        maintenance: bool,
    ) -> Result<()> {
        let Now { now, m, .. } = t;
        self.advance_options_authority(m, now)?;
        if self.swing_plan_done_for != Some(self.config.session)
            && self.config.sleeves.cash_swing.capital > nivra_core::finance::Amount::ZERO
            && !self.p.halted
            && !self.p.stopped
            && !self.p.closed
        {
            let outcome = crate::runtime::swing::execute_open(
                &mut self.db,
                &self.config,
                &mut self.p,
                &self.scan,
                &self.tradable_by_key,
                &self.tradable,
                now,
                &mut crate::runtime::swing::persist_swing_fill,
            )?;
            if outcome.complete {
                self.swing_plan_done_for = Some(self.config.session);
                self.pending_swing_keys.clear();
            } else if outcome.changed {
                self.pending_swing_keys =
                    crate::runtime::swing::pending_order_keys(&self.db, self.config.session)
                        .unwrap_or_default()
                        .into_iter()
                        .collect();
            }
        }
        self.fast_trade(now, events)?;
        if self.p.halted {
            return Ok(());
        }
        let Some(u) = self.universe.clone() else {
            return Ok(());
        };
        let feed_settings = self.feed_settings().cloned();
        let discovery = self
            .event_config
            .as_ref()
            .and_then(|cfg| cfg.discovery.as_ref());
        let scan_batch = feed_settings
            .as_ref()
            .map(|s| s.rest_batch_size)
            .unwrap_or_else(|| {
                discovery
                    .and_then(|d| d.scan_batch_size)
                    .unwrap_or(super::super::super::discovery::DEFAULT_SCAN_BATCH_SIZE)
            });
        let ranking_window = discovery
            .and_then(|d| d.ranking_window_ms)
            .unwrap_or(super::super::super::discovery::DEFAULT_RANKING_WINDOW_MS);
        let rank_due = now - self.last_rank >= self.rank_interval();
        let promotion_due = self.strategy_promotion_at(now).is_some_and(|at| now >= at);
        let mut feed_fallback = self.feed_health["fallback"] != false;
        let due_retry = self.feed_retry_deadline().filter(|&at| at <= now);
        let mut slow_work = false;
        if maintenance
            || rank_due
            || promotion_due
            || due_retry.is_some()
            || events.contains(ControllerEvent::FeedState)
        {
            slow_work = true;
            if let Some(at) = due_retry {
                self.checked_feed_retry = at;
            }
            self.scan.screens = Some(
                discovery
                    .and_then(|d| d.screens.clone())
                    .unwrap_or_else(nivra_core::execution::ScreenPolicy::recommended),
            );
            (feed_fallback, _) = self.poll_feed(&u, now, feed_settings.as_ref())?;
        }
        if now - self.last_scan >= self.scan_interval()
            && m < self.config.execution.session_end_minute
        {
            slow_work = true;
            self.scan_batch(
                &u,
                now,
                scan_batch,
                ranking_window,
                feed_settings.is_some() && !feed_fallback,
            )?;
        }
        slow_work |= self.option_depth_read(now)?;
        let mut ranked = false;
        if rank_due {
            slow_work = true;
            ranked = self.request_rank(&u, now)?;
            self.last_rank = now;
        }
        // The worker's rank lands on whichever pass follows it, usually the
        // one its `Rank` event starts.
        if let Some(result) = self.rank_worker.take() {
            slow_work = true;
            ranked |= self.apply_rank(result, now)?;
        }
        slow_work |= self.reconcile_strategy_inputs(now, ranked)?;
        // Frames pushed during the slow phases are committed now, after
        // protection, not on the next pass. Skip when no slow work ran.
        if slow_work {
            self.fast_trade(millis(), &Events::default())?;
        }
        if let Some(settings) = feed_settings.as_ref()
            && self.depth_rest_wanted(now)
            && now - self.last_depth >= settings.depth_poll_ms
            && !self.quote_reads.pending(ReadKind::Depth)
        {
            self.last_depth = now;
            if !feed_fallback || settings.full_depth() {
                self.depth_read(now, settings)?;
            } else if !self.tape.is_empty() {
                self.tape_gap(now, "feed_fallback", 0)?;
            }
        }
        Ok(())
    }

    /// Returns `(fallback, fresh)` for this pass's market feed.
    pub(super) fn poll_feed(
        &mut self,
        u: &Universe,
        now: i64,
        feed_settings: Option<&market_feed::Settings>,
    ) -> Result<(bool, bool)> {
        let c = &self.config;
        let mut feed_fallback = true;
        let mut feed_fresh = false;
        if let Some(settings) = feed_settings {
            if self.feed_worker.is_none() && !self.p.halted {
                match market_feed::Worker::start(
                    c,
                    &u.instruments,
                    settings.clone(),
                    self.events.notify(),
                ) {
                    Ok(worker) => {
                        // Pin positions from the opening book and any pending
                        // swing opening orders on socket B.
                        let held = self.held_and_swing_instruments();
                        worker.set_full_demand(market_feed::Demand {
                            held: &held,
                            chain: &self.option_instruments,
                            ranked: Vec::new(),
                            tape: Vec::new(),
                            notify_strategy: false,
                            notify_chain: Vec::new(),
                        })?;
                        self.feed_worker = Some(worker);
                    }
                    Err(_) => {
                        note_feed_health(&self.feature_store, now, false);
                        self.feed_health = serde_json::json!({"mode":"ltpc","fallback":true,"reason":"feed_setup_blocked"})
                    }
                }
            }
            if let Some(worker) = &self.feed_worker {
                let want_points = now - self.last_rank >= settings.tick_ms
                    || self.strategy_promotion_at(now).is_some_and(|at| now >= at);
                let mut snapshot = worker.snapshot(want_points)?;
                note_feed_health(&self.feature_store, snapshot.now, !snapshot.fallback);
                self.feed_health = snapshot.health;
                self.feed_full_live = snapshot.full_live;
                self.feed_carried = snapshot.carried;
                let depth = self.depth_health(settings, snapshot.now);
                self.feed_health["depth"] = depth;
                self.feed_chain_silent = snapshot.chain_silent.clone();
                feed_fallback = snapshot.fallback;
                if want_points {
                    let mut store = self
                        .feature_store
                        .lock()
                        .map_err(|_| Fail::new("feature_store_lock"))?;
                    market_feed::observe_cache(
                        &mut self.scan,
                        &u.instruments,
                        &snapshot.points,
                        settings,
                        snapshot.now,
                        snapshot.activity,
                        Some(&mut store),
                    )?;
                    drop(store);
                    feed_fresh = !snapshot.fallback;
                    // The pushed chain replaces the REST chain read while it streams.
                    let mut chain_moved = false;
                    for instrument in &self.option_instruments {
                        if let Some(point) = snapshot.full.get(&instrument.key) {
                            let sample =
                                self.scan.samples.entry(instrument.key.clone()).or_default();
                            chain_moved |= market_feed::observe_depth(sample, instrument, point)?;
                        }
                    }
                    if chain_moved && let Some(run) = self.runs.get_mut(&SleeveId::Options) {
                        run.request_observation();
                    }
                    self.derivatives_context = snapshot.derivatives.take();
                    if c.index_feeds.enabled {
                        // Non-tradeable index context: separate store so
                        // cash market medians and screens stay unchanged.
                        let mut index_store = self
                            .index_features
                            .lock()
                            .map_err(|_| Fail::new("feature_store_lock"))?;
                        for key in &c.index_feeds.keys {
                            if let Some(point) = snapshot.points.get(key) {
                                super::super::observe_feature(
                                    &mut index_store,
                                    key,
                                    point.price,
                                    point.receipt,
                                );
                            }
                        }
                        self.index_context = super::super::IndexContext::capture(
                            c,
                            &snapshot.points,
                            &index_store,
                            settings,
                            snapshot.now,
                            snapshot.activity,
                        );
                    }
                    if snapshot.full_live {
                        self.record_pushed_chain(&snapshot.full, now);
                    }
                }
            }
            self.note_feed_transition(feed_fallback)?;
        } else {
            if let Ok(mut store) = self.feature_store.lock() {
                store.record_feed_health(now, false);
            }
            self.feed_worker = None;
            self.feed_full_live = false;
            self.feed_carried.clear();
            self.feed_chain_silent.clear();
            self.feed_health = serde_json::json!({"mode":"rest","fallback":false});
        }
        Ok((feed_fallback, feed_fresh))
    }

    /// Journal and alert a feed fallback or recovery once per transition.
    pub(super) fn note_feed_transition(&mut self, feed_fallback: bool) -> Result<()> {
        if feed_fallback && !self.feed_fallback_seen && !self.feed_health["reason"].is_null() {
            eprintln!(
                "market_feed_fallback reason={} fallback=rate_limited_rest",
                self.feed_health["reason"]
                    .as_str()
                    .unwrap_or("feed_unavailable")
            );
            let health = self.feed_health.to_string();
            self.persist_book(millis(), None, Some(&health), "market_feed_fallback")?;
            self.alerts.emit(Event::MarketFeedFallback,self.config.session,serde_json::json!({"reason":self.feed_health["reason"],"feed_generation":self.feed_health["reconnects"],"fallback":"rate_limited_rest"}));
            self.feed_fallback_seen = true;
        } else if !feed_fallback && self.feed_fallback_seen {
            eprintln!("market_feed_recovered mode=ltpc");
            let health = self.feed_health.to_string();
            self.persist_book(millis(), None, Some(&health), "market_feed_recovered")?;
            self.alerts.emit(
                Event::MarketFeedRecovered,
                self.config.session,
                serde_json::json!({"feed_generation":self.feed_health["reconnects"]}),
            );
            self.feed_fallback_seen = false;
        }
        Ok(())
    }

    /// Next timestamp at which a batched held-position REST refresh is due.
    /// Shared by `trade_wait` and `protection_read` so streaming holdings with
    /// fresh quotes sleep until the earliest holding approaches
    /// `HELD_REFRESH_LEAD_MS` instead of spinning at `Duration::ZERO`.
    pub(super) fn next_protection_deadline(&self, now: i64) -> Option<i64> {
        if self.p.positions.is_empty() || self.quote_reads.pending(ReadKind::Held) {
            return None;
        }
        let cooldown_end = self.last_protection_read.saturating_add(HELD_POLL_MS);
        let session = self.p.options.as_ref().map_or_else(
            || nivra_core::time::ExchangeDate::from_date(self.config.session).ok(),
            |catalog| Some(catalog.session),
        );
        let expiring = |key: &str| {
            session.is_some_and(|session| {
                self.p
                    .option_contract(key)
                    .is_some_and(|contract| contract.expiry <= session)
            })
        };
        let mut earliest_due = i64::MAX;
        for position in self.p.positions.values() {
            if expiring(&position.instrument.key) {
                earliest_due = now;
                break;
            }
            let due_from_quote = crate::runtime::strategy::selection::executable(
                &self.scan,
                &position.instrument.key,
                now,
            )
            .map(|q| q.oldest_clock());
            earliest_due =
                earliest_due.min(holding_refresh_due(now, position.marked_at, due_from_quote));
        }
        Some(cooldown_end.max(earliest_due))
    }

    fn protection_read(&mut self, now: i64) -> Result<()> {
        if self
            .next_protection_deadline(now)
            .is_some_and(|at| now >= at)
        {
            // One batched REST quote read covers up to 500 keys at the same
            // quota cost as a single key, so refresh every open holding
            // together to prevent staggered positions from crossing 2 s
            // while `last_protection_read` is on cooldown.
            let held: Vec<_> = self
                .p
                .positions
                .values()
                .map(|p| p.instrument.clone())
                .collect();
            self.quote_reads.request(ReadKind::Held, held)?;
            self.last_protection_read = now;
        }
        Ok(())
    }

    /// Request the next scanner read: the next chunk of the universe walk.
    /// While the stream is live it reads metadata only. This read has no
    /// stream equivalent: socket A is LTPC only, so circuit bands, traded
    /// volume and the dated instrument master come from REST for every name,
    /// streamed or not (#53).
    pub(super) fn scan_batch(
        &mut self,
        u: &Universe,
        now: i64,
        scan_batch: usize,
        ranking_window: i64,
        live_feed: bool,
    ) -> Result<()> {
        let probe = ReadKind::Scanner {
            metadata_only: true,
        };
        if self.quote_reads.pending(probe) {
            return Ok(());
        }
        let start = self.scan.cursor;
        if start >= u.instruments.len() {
            return Err(Fail::new("scanner_cursor_identity").into());
        }
        let instruments =
            u.instruments[start..(start + scan_batch).min(u.instruments.len())].to_vec();
        self.scan
            .ranking
            .retain(|(_, _, at)| now - *at <= ranking_window);
        self.quote_reads.request(
            ReadKind::Scanner {
                metadata_only: live_feed,
            },
            instruments,
        )
    }

    /// True when any near-ATM option contract that the options strategy
    /// evaluates lacks a fresh executable quote inside `HELD_REFRESH_LEAD_MS`.
    fn near_atm_option_stale(&self, now: i64) -> bool {
        if !self.runs.contains_key(&SleeveId::Options) || self.option_instruments.is_empty() {
            return false;
        }
        let near = option_inputs::strategy_keys(&self.p, &self.index_context, &self.config);
        near.iter().any(|key| {
            crate::runtime::strategy::selection::executable(&self.scan, key, now)
                .is_none_or(|q| now.saturating_sub(q.oldest_clock()) >= HELD_REFRESH_LEAD_MS)
        })
    }

    /// The REST chain read. While socket B streams the chain this covers
    /// silent strikes on the slow cadence and prioritizes stale near-ATM
    /// strikes on the faster 5 s cadence so quiet option strikes stay fresh.
    fn option_depth_read(&mut self, now: i64) -> Result<bool> {
        if self.option_instruments.is_empty() || self.quote_reads.pending(ReadKind::Options) {
            return Ok(false);
        }
        let near_stale = self.feed_full_live && self.near_atm_option_stale(now);
        let poll_ms = if !self.feed_full_live || near_stale {
            OPTION_CHAIN_POLL_MS
        } else {
            OPTION_CHAIN_SILENT_POLL_MS
        };
        if now - self.last_option_read < poll_ms {
            return Ok(false);
        }
        let near_keys: BTreeSet<String> = if near_stale {
            option_inputs::strategy_keys(&self.p, &self.index_context, &self.config)
                .into_iter()
                .collect()
        } else {
            BTreeSet::new()
        };
        let keys = self
            .option_instruments
            .iter()
            .filter(|instrument| {
                !self.feed_full_live
                    || self.feed_chain_silent.contains(&instrument.key)
                    || (near_stale
                        && near_keys.contains(&instrument.key)
                        && crate::runtime::strategy::selection::executable(
                            &self.scan,
                            &instrument.key,
                            now,
                        )
                        .is_none_or(|q| {
                            now.saturating_sub(q.oldest_clock()) >= HELD_REFRESH_LEAD_MS
                        }))
            })
            .cloned()
            .collect::<Vec<_>>();
        if keys.is_empty() {
            return Ok(false);
        }
        self.quote_reads.request(ReadKind::Options, keys)?;
        self.last_option_read = now;
        Ok(true)
    }

    /// Archive the pushed chain on the REST poll's cadence, one row per
    /// contract with its original receipt, so option replays stay continuous.
    fn record_pushed_chain(&mut self, pushed: &BTreeMap<String, market_feed::Point>, now: i64) {
        if self.option_instruments.is_empty() || now - self.last_option_depth < OPTION_CHAIN_POLL_MS
        {
            return;
        }
        self.last_option_depth = now;
        let Some(writer) = &self.archive else {
            return;
        };
        use crate::runtime::market_archive::options as evidence;
        let rows = self
            .option_instruments
            .iter()
            .map(|instrument| {
                let point = pushed.get(&instrument.key);
                let quote = self
                    .scan
                    .samples
                    .get(&instrument.key)
                    .and_then(|sample| sample.executable.as_ref())
                    .filter(|quote| point.is_some_and(|point| quote.receipt == point.receipt));
                evidence::pushed_observation(
                    &instrument.key,
                    point.map(|point| (point.price, point.source)),
                    point.and_then(|point| point.open_interest),
                    quote,
                )
            })
            .collect();
        let spot = crate::runtime::options::spot_quote(&self.index_context, &self.config, now);
        writer.options.offer(
            self.config.session,
            now,
            nivra_store::market_archive::options::OptionEvidence::Poll(
                nivra_store::market_archive::options::OptionPoll {
                    requested_ms: now,
                    spot: spot.as_ref().map(evidence::spot),
                    rows,
                },
            ),
        );
    }

    /// Hand the universe rank to its worker with a snapshot of the scanner.
    /// Without discovery settings the twenty-name prospect pick runs here.
    /// Returns whether the shortlist candidates changed on this thread.
    fn request_rank(&mut self, u: &Arc<Universe>, now: i64) -> Result<bool> {
        let Some(settings) = self
            .event_config
            .as_ref()
            .and_then(|cfg| cfg.discovery.as_ref())
        else {
            if !self.runs.contains_key(&SleeveId::CashIntraday) {
                return Ok(false);
            }
            let started = std::time::Instant::now();
            self.depth_candidates = crate::runtime::strategy::prospects(&self.scan, now, 20)?
                .into_iter()
                .map(|prospect| (prospect.key, Some(prospect.score)))
                .collect();
            self.latency.record(Stage::Rank, started.elapsed());
            return Ok(true);
        };
        let checkpoint = (now.saturating_sub(self.last_scanner_checkpoint)
            >= super::SCANNER_CHECKPOINT_MS)
            .then(|| self.config.directory.clone());
        if checkpoint.is_some() {
            self.last_scanner_checkpoint = now;
        }
        let scan = Arc::new(self.scan.clone());
        self.rank_scan = Some(Arc::clone(&scan));
        self.rank_worker.request(RankRequest {
            epoch: self.rank_epoch,
            scan,
            universe: Arc::clone(u),
            settings: settings.clone(),
            now: millis(),
            checkpoint,
        });
        Ok(false)
    }

    /// Apply a finished rank: the agent ranking and research tape, the
    /// fresh-count alert, the shortlist candidates and the dashboard
    /// projection. A rank made for an earlier book, or after discovery was
    /// switched off, is dropped. Returns whether it was applied.
    fn apply_rank(&mut self, result: RankResult, now: i64) -> Result<bool> {
        self.latency.record(Stage::Rank, result.elapsed);
        let Some(settings) = self
            .event_config
            .as_ref()
            .and_then(|cfg| cfg.discovery.as_ref())
            .filter(|_| result.epoch == self.rank_epoch)
        else {
            return Ok(false);
        };
        let c = &self.config;
        let projection = result.projection;
        if let Some(agent) = self.agent.as_ref() {
            self.live_ranking = Arc::new(result.ranking);
            self.tape.observe(now, &self.live_ranking, agent.top_k());
        }
        let fresh_count = projection["fresh_count"].as_u64().unwrap_or(0);
        let fraction = settings
            .market_feed
            .as_ref()
            .map(|s| s.fresh_drop_alert_fraction)
            .unwrap_or_else(|| market_feed::Settings::default().fresh_drop_alert_fraction);
        if scanner_fresh_drop_feed_ready(&self.feed_health)
            && let Some(previous) = self.previous_fresh_count
            && scanner_fresh_drop(previous, fresh_count, fraction)
        {
            fresh_drop_alert(
                c,
                &self.alerts,
                &self.feed_health,
                previous,
                &projection,
                fresh_count,
            );
        }
        // A fallback projection must not seed the next live baseline.
        // The first established stream projection only seeds it;
        // drops compare consecutive live projections.
        self.previous_fresh_count =
            scanner_fresh_drop_feed_ready(&self.feed_health).then_some(fresh_count);
        self.scan_telemetry = serde_json::json!({
            "scan_latency_ms":result.elapsed.as_secs_f64() * 1000.0,
            "instruments_scanned":result.instruments_scanned,
            "eligible":projection["eligible_count"],
            "stale":projection["stale_count"],
            "rank_requests_coalesced":self.rank_worker.coalesced(),
        });
        self.depth_candidates = result.candidates;
        self.discovery_projection = Some((result.ranked_at, Arc::new(projection)));
        Ok(true)
    }

    /// Order-book depth for the keys no socket carries. Socket B streams Full
    /// depth for held names, the shortlist, the research tape and the chain,
    /// so a key it carries is not read here: its depth is the pushed frame,
    /// with that frame's original receipt (#53). REST covers only the
    /// unstreamed tail — a key over the socket's budget, or every key while
    /// the socket is down or not configured.
    fn depth_read(&mut self, now: i64, settings: &market_feed::Settings) -> Result<()> {
        let (keys, dropped) = self.rest_depth_keys(settings, now);
        let shortlist = keys
            .iter()
            .filter_map(|key| {
                self.tradable_by_key
                    .get(*key)
                    .map(|&i| self.tradable[i].clone())
            })
            .collect::<Vec<_>>();
        if dropped > 0 {
            self.tape_gap(now, "depth_batch_full", dropped)?;
        }
        if !shortlist.is_empty() {
            self.quote_reads.request(ReadKind::Depth, shortlist)?;
        }
        Ok(())
    }

    /// True when a carried shortlist key currently has a fresh executable quote
    /// from the Full socket (within `HELD_REFRESH_LEAD_MS`). Quiet carried keys
    /// fall through to the bounded batched REST depth poll so stale websocket
    /// quotes never starve active intraday prospects.
    fn carried_fresh(&self, key: &str, now: i64) -> bool {
        self.feed_carried.contains(key)
            && crate::runtime::strategy::selection::executable(&self.scan, key, now)
                .is_some_and(|q| now.saturating_sub(q.oldest_clock()) < HELD_REFRESH_LEAD_MS)
    }

    /// The keys one REST depth read covers: the shortlist first, then the
    /// research tape's watched names, minus held names and carried names that
    /// already have fresh pushed depth.
    pub(in crate::runtime::wide) fn rest_depth_keys(
        &self,
        settings: &market_feed::Settings,
        now: i64,
    ) -> (Vec<&str>, usize) {
        let held_keys = self
            .p
            .positions
            .keys()
            .map(String::as_str)
            .collect::<BTreeSet<_>>();
        let shortlist_keys = self
            .pending_swing_keys
            .iter()
            .chain(self.strategy_inputs.selection().iter())
            .map(String::as_str)
            .filter(|key| !held_keys.contains(key))
            .collect::<Vec<_>>();
        let fresh_carried: BTreeSet<String> = self
            .feed_carried
            .iter()
            .filter(|key| !shortlist_keys.contains(&key.as_str()) || self.carried_fresh(key, now))
            .cloned()
            .collect();
        // The tape shares this read: one request whatever its key count, so
        // only the batch and request key limits bound it, never the shortlist.
        let cap = settings
            .rest_batch_size
            .min(self.config.quote_keys.max_keys)
            .max(shortlist_keys.len());
        self.tape
            .batch(&shortlist_keys, &held_keys, &fresh_carried, cap)
    }

    /// True when some key still needs the REST depth read: either not carried
    /// by the live socket, or a carried shortlist key whose pushed quote aged
    /// past `HELD_REFRESH_LEAD_MS`.
    pub(in crate::runtime::wide) fn depth_rest_wanted(&self, now: i64) -> bool {
        let uncarried =
            |key: &String| !self.p.positions.contains_key(key) && !self.feed_carried.contains(key);
        let shortlist_stale =
            |key: &String| !self.p.positions.contains_key(key) && !self.carried_fresh(key, now);
        self.pending_swing_keys.iter().any(uncarried)
            || self.strategy_inputs.selection().iter().any(shortlist_stale)
            || self.tape.watched().any(uncarried)
    }

    /// Where executable depth comes from now, and how much of it the REST poll
    /// still covers. A silent carried key is reported by `key_health` under its
    /// family rather than declared a dead market, and a silent chain strike
    /// keeps its own per-key read (`sockets.full.chain_silent`).
    pub(in crate::runtime::wide) fn depth_health(
        &self,
        settings: &market_feed::Settings,
        now: i64,
    ) -> serde_json::Value {
        let (keys, dropped) = self.rest_depth_keys(settings, now);
        let rest = keys.len();
        let reason = if !settings.full_depth() {
            Some("depth_mode_rest")
        } else if !self.feed_full_live {
            Some("feed_full_down")
        } else if rest > 0 {
            Some("unstreamed_tail")
        } else {
            None
        };
        serde_json::json!({
            "source": if !settings.full_depth() || !self.feed_full_live {
                "rest"
            } else if rest == 0 {
                "pushed"
            } else {
                "mixed"
            },
            "reason": reason,
            "carried_keys": self.feed_carried.len(),
            "rest_keys": rest,
            "dropped_keys": dropped,
            "rest_poll_ms": settings.depth_poll_ms,
            "rest_reads_per_min": if rest == 0 {
                0.0
            } else {
                60_000.0 / settings.depth_poll_ms as f64
            },
        })
    }

    /// Journal a stretch the research tape could not cover.
    pub(super) fn tape_gap(&mut self, now: i64, reason: &str, dropped: usize) -> Result<()> {
        let body = serde_json::json!({"reason":reason,"watched":self.tape.len(),"dropped":dropped});
        self.persist_book(now, None, Some(&body.to_string()), QUOTE_TAPE_GAP_EVENT)
    }
}

fn holding_refresh_due(now: i64, marked_at: i64, quote_oldest: Option<i64>) -> i64 {
    let due_from_mark = marked_at.saturating_add(HELD_REFRESH_LEAD_MS);
    let due_from_quote = quote_oldest.map_or(now, |at| at.saturating_add(HELD_REFRESH_LEAD_MS));
    due_from_mark.min(due_from_quote)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_holding_deadline_waits_for_lead_time_instead_of_spinning() {
        let now = 1_797_830_000_000_i64;
        // Stale last_protection_read (cooldown already expired), but the
        // holding received a fresh WS quote 100 ms ago.
        let last_protection_read = now - 60_000;
        let cooldown_end = last_protection_read.saturating_add(HELD_POLL_MS);
        let due = holding_refresh_due(now, now - 100, Some(now - 100));
        let deadline = cooldown_end.max(due);
        assert_eq!(deadline, now + HELD_REFRESH_LEAD_MS - 100);
        assert!(deadline > now, "fresh holdings must never spin trade_wait");

        // Once the quote ages past HELD_REFRESH_LEAD_MS, deadline becomes due.
        let stale_due = holding_refresh_due(
            now,
            now - HELD_REFRESH_LEAD_MS,
            Some(now - HELD_REFRESH_LEAD_MS),
        );
        assert!(cooldown_end.max(stale_due) <= now);
    }
}
