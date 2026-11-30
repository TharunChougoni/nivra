//! In-session market reads, scanning, ranking and depth reads.
use super::*;

use super::quotes::ReadKind;
use crate::runtime::controller_events::{Event as ControllerEvent, Events};
use crate::runtime::subscription_plan::{RestChunk, RestPosition, next_rest_chunk};

const QUOTE_POLL_MS: i64 = 2000;
/// The Nifty chain read. Every REST read shares 1,800 reads per 30 minutes;
/// at 5 s the chain, scanner, depth and one held option stay under it.
const OPTION_CHAIN_POLL_MS: i64 = 5000;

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
            settings
                .rest_interval_ms(self.feed_fallback_seen || self.feed_health["fallback"] == true)
        } else {
            self.event_config
                .as_ref()
                .and_then(|cfg| cfg.discovery.as_ref())
                .and_then(|d| d.scan_interval_ms)
                .unwrap_or(8000)
        }
    }

    fn rank_interval(&self) -> i64 {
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
        include(
            !self.p.positions.is_empty() && !self.quote_reads.pending(ReadKind::Held),
            self.last_protection_read,
            QUOTE_POLL_MS,
        );
        if !self.p.halted && self.universe.is_some() {
            include(
                self.history_admitted()
                    && self.read_failure.is_none()
                    && !self.quote_reads.pending(ReadKind::Plan),
                self.last_plan_read,
                QUOTE_POLL_MS,
            );
            include(
                !self.quote_reads.pending(ReadKind::Scanner {
                    metadata_only: false,
                    chunk: RestChunk::Universe { start: 0, end: 0 },
                }),
                self.last_scan,
                self.scan_interval(),
            );
            include(
                !self.option_instruments.is_empty() && !self.quote_reads.pending(ReadKind::Options),
                self.last_option_depth,
                OPTION_CHAIN_POLL_MS,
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
                    !self.quote_reads.pending(ReadKind::Depth),
                    self.last_depth,
                    settings.depth_poll_ms,
                );
            }
        }
        let reads = at.map(|at| Duration::from_millis(at.saturating_sub(now).max(0) as u64));
        let worker = self
            .strategy
            .as_ref()
            .filter(|run| (!self.p.halted && self.universe.is_some()) || run.has_call())
            .map(|run| run.time_until_due(now));
        reads.into_iter().chain(worker).min()
    }

    pub(super) fn service_strategy_reply(&mut self, now: i64, changed: bool) -> Result<()> {
        self.commit_pushed_depth()?;
        self.commit_protection()?;
        self.protection_read(now)?;
        if let Some(run) = &mut self.strategy {
            run.refresh_choice(&self.db, &self.config, now, changed)?;
            run.poll(
                &mut self.db,
                &self.config,
                &mut self.p,
                &mut self.scan,
                &millis,
            )?;
        }
        Ok(())
    }

    pub(super) fn trade_session(
        &mut self,
        t: Now,
        history_admitted: bool,
        events: &Events,
        maintenance: bool,
    ) -> Result<()> {
        let Now { now, m, .. } = t;
        self.service_strategy_reply(now, events.contains(ControllerEvent::Choice))?;
        self.commit_market_reads()?;
        if self.p.halted {
            return Ok(());
        }
        let Some(u) = self.universe.clone() else {
            return Ok(());
        };
        // Handle a changed choice and dispatch before scheduled ranking.
        if !events.contains(ControllerEvent::FeedState)
            && let Some(run) = self.strategy.as_ref()
        {
            if !self.strategy_inputs.selected_for(run.desired_id()) {
                self.reconcile_strategy_inputs(now, false)?;
            }
            self.observe_strategy()?;
        }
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
        let freshness = discovery
            .and_then(|d| d.quote_freshness_ms)
            .unwrap_or(super::super::super::discovery::MAX_QUOTE_FRESHNESS_MS);
        let rank_due = now - self.last_rank >= self.rank_interval();
        let promotion_due = self.strategy_promotion_at(now).is_some_and(|at| now >= at);
        let mut feed_fallback = self.feed_health["fallback"] != false;
        let due_retry = self.feed_retry_deadline().filter(|&at| at <= now);
        if maintenance
            || rank_due
            || promotion_due
            || due_retry.is_some()
            || events.contains(ControllerEvent::FeedState)
        {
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
        self.plan_read(history_admitted, now)?;
        if now - self.last_scan >= self.scan_interval()
            && m < self.config.execution.session_end_minute
        {
            self.scan_batch(
                &u,
                now,
                scan_batch,
                ranking_window,
                feed_settings.as_ref().filter(|_| !feed_fallback),
            )?;
        }
        self.option_depth_read(now)?;
        if rank_due {
            self.rank(&u, now)?;
            self.last_rank = now;
        }
        self.reconcile_strategy_inputs(now, rank_due)?;
        self.observe_strategy()?;
        if let Some(settings) = feed_settings.as_ref()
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
        if maintenance || events.contains(ControllerEvent::Quotes) {
            self.clear_read_block(freshness)?;
        }
        Ok(())
    }

    /// Returns `(fallback, fresh)` for this pass's market feed.
    pub(super) fn poll_feed(
        &mut self,
        u: &Universe,
        now: i64,
        feed_settings: Option<&super::super::super::market_feed::Settings>,
    ) -> Result<(bool, bool)> {
        let c = &self.config;
        let mut feed_fallback = true;
        let mut feed_fresh = false;
        if let Some(settings) = feed_settings {
            // Wait for the traded values so the stream pool takes the liquid names.
            if self.feed_worker.is_none() && !self.p.halted && self.volume_history_loaded {
                let ordered = super::super::super::market_feed::stream_order(
                    &u.instruments,
                    &self.traded_values,
                );
                match super::super::super::market_feed::Worker::start(
                    c,
                    &ordered,
                    settings.clone(),
                    self.events.notify(),
                ) {
                    Ok(worker) => {
                        // Full-feed promotion hook. Pin positions from the opening book.
                        let held: Vec<_> = self
                            .p
                            .positions
                            .values()
                            .map(|position| position.instrument.clone())
                            .collect();
                        worker.set_promoted_keys(&held, 0, [], false)?;
                        self.feed_worker = Some(worker);
                    }
                    Err(_) => {
                        note_feed_health(&self.feature_store, now, false);
                        self.feed_health = serde_json::json!({"mode":"ltpc","fallback":true,"reason":"feed_setup_blocked"})
                    }
                }
            }
            if let Some(worker) = &self.feed_worker {
                let (points, health, fallback, feed_now, activity) = worker.snapshot()?;
                note_feed_health(&self.feature_store, feed_now, !fallback);
                self.feed_health = health;
                feed_fallback = fallback;
                if now - self.last_rank >= settings.tick_ms
                    || self.strategy_promotion_at(now).is_some_and(|at| now >= at)
                {
                    let mut store = self
                        .feature_store
                        .lock()
                        .map_err(|_| Fail::new("feature_store_lock"))?;
                    super::super::super::market_feed::observe_cache(
                        &mut self.scan,
                        &u.instruments,
                        &points,
                        settings,
                        feed_now,
                        activity,
                        Some(&mut store),
                    )?;
                    feed_fresh = !fallback;
                    if c.index_feeds.enabled {
                        // Non-tradeable index context: separate store so
                        // cash market medians and screens stay unchanged.
                        let mut index_store = self
                            .index_features
                            .lock()
                            .map_err(|_| Fail::new("feature_store_lock"))?;
                        for key in &c.index_feeds.keys {
                            if let Some(point) = points.get(key) {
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
                            &points,
                            &index_store,
                            settings,
                            feed_now,
                            activity,
                        );
                    }
                }
            }
            self.note_feed_transition(feed_fallback)?;
        } else {
            if let Ok(mut store) = self.feature_store.lock() {
                store.record_feed_health(now, false);
            }
            self.feed_worker = None;
            self.feed_health = serde_json::json!({"mode":"rest","fallback":false});
        }
        Ok((feed_fallback, feed_fresh))
    }

    /// Journal and alert a feed fallback or recovery once per transition.
    pub(super) fn note_feed_transition(&mut self, feed_fallback: bool) -> Result<()> {
        let c = &self.config;
        if feed_fallback && !self.feed_fallback_seen && !self.feed_health["reason"].is_null() {
            eprintln!(
                "market_feed_fallback reason={} fallback=rate_limited_rest",
                self.feed_health["reason"]
                    .as_str()
                    .unwrap_or("feed_unavailable")
            );
            persist(
                &mut self.db,
                c,
                &self.p,
                millis(),
                None,
                Some(&self.feed_health.to_string()),
                "market_feed_fallback",
            )?;
            self.alerts.emit(Event::MarketFeedFallback,c.session,serde_json::json!({"reason":self.feed_health["reason"],"feed_generation":self.feed_health["reconnects"],"fallback":"rate_limited_rest"}));
            self.feed_fallback_seen = true;
        } else if !feed_fallback && self.feed_fallback_seen {
            eprintln!("market_feed_recovered mode=ltpc");
            persist(
                &mut self.db,
                c,
                &self.p,
                millis(),
                None,
                Some(&self.feed_health.to_string()),
                "market_feed_recovered",
            )?;
            self.alerts.emit(
                Event::MarketFeedRecovered,
                c.session,
                serde_json::json!({"feed_generation":self.feed_health["reconnects"]}),
            );
            self.feed_fallback_seen = false;
        }
        Ok(())
    }

    fn protection_read(&mut self, now: i64) -> Result<()> {
        if now - self.last_protection_read >= QUOTE_POLL_MS
            && !self.p.positions.is_empty()
            && !self.quote_reads.pending(ReadKind::Held)
        {
            // A cash holding with a fresh pushed full-depth quote is already
            // protected by `commit_pushed_depth`; a REST read would only spend
            // the shared read quota. Options keep the read: it carries expiry.
            let held: Vec<_> = self
                .p
                .positions
                .values()
                .filter(|p| {
                    nivra_core::market::Segment::from_key(&p.instrument.key)
                        == Some(nivra_core::market::Segment::NseFo)
                        || crate::runtime::strategy::selection::executable(
                            &self.scan,
                            &p.instrument.key,
                            now,
                        )
                        .is_none()
                })
                .map(|p| p.instrument.clone())
                .collect();
            if !held.is_empty() {
                self.quote_reads.request(ReadKind::Held, held)?;
            }
            self.last_protection_read = now;
        }
        if now - self.last_shadow_read >= QUOTE_POLL_MS
            && let Some(run) = &self.strategy
            && let Some(slot) = run.shadow_slot()
            && !self.quote_reads.pending(ReadKind::ShadowHeld)
        {
            let held: Vec<_> = run
                .shadow_held()
                .into_iter()
                .filter(|i| {
                    !self.p.positions.contains_key(&i.key)
                        && (!self.full_strategy_depth()
                            || crate::runtime::strategy::selection::executable(
                                &self.scan, &i.key, now,
                            )
                            .is_none())
                })
                .collect();
            if !held.is_empty() {
                if self
                    .quote_reads
                    .request(ReadKind::ShadowHeld, held)
                    .is_err()
                {
                    slot.receipt_gap();
                }
                self.last_shadow_read = now;
            }
        }
        Ok(())
    }

    pub(super) fn plan_read(&mut self, history_admitted: bool, now: i64) -> Result<()> {
        let c = &self.config;
        if history_admitted
            && self.read_failure.is_none()
            && !self.p.halted
            && now - self.last_plan_read >= QUOTE_POLL_MS
            && !self.quote_reads.pending(ReadKind::Plan)
        {
            self.last_plan_read = now;
            let Some(plan) = redecision::active_plan(&self.db, c)? else {
                return Ok(());
            };
            let actions: Vec<planner::Verdict> = serde_json::from_value(plan["verdicts"].clone())?;
            let mut pending = Vec::new();
            for a in actions {
                let done: bool = self.db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM planner_action WHERE decision=? AND idx=?)",
                    rusqlite::params![
                        plan["decision_id"]
                            .as_str()
                            .ok_or("planner_saved_plan_invalid")?,
                        a.index as i64
                    ],
                    |r| r.get(0),
                )?;
                if !done {
                    pending.push(a);
                }
            }
            let actions = pending;
            let planned: Vec<_> = self
                .tradable
                .iter()
                .filter(|i| {
                    actions
                        .iter()
                        .any(|v| v.action.as_ref().is_some_and(|a| a.instrument_key == i.key))
                })
                .cloned()
                .collect();
            if !planned.is_empty() {
                self.quote_reads.request(ReadKind::Plan, planned)?;
            }
        }
        Ok(())
    }

    /// Request the next scanner read. With a mixed stream, names outside the
    /// stream get a REST price between the metadata walks of the universe.
    pub(super) fn scan_batch(
        &mut self,
        u: &Universe,
        now: i64,
        scan_batch: usize,
        ranking_window: i64,
        live_feed: Option<&super::super::super::market_feed::Settings>,
    ) -> Result<()> {
        let probe = ReadKind::Scanner {
            metadata_only: true,
            chunk: RestChunk::Universe { start: 0, end: 0 },
        };
        if self.quote_reads.pending(probe) {
            return Ok(());
        }
        if self.scan.cursor >= u.instruments.len() {
            return Err(Fail::new("scanner_cursor_identity").into());
        }
        let overflow: Vec<Instrument> = match live_feed {
            Some(settings) if settings.full_depth() => u
                .instruments
                .iter()
                .filter(|i| {
                    self.scan
                        .samples
                        .get(&i.key)
                        .is_none_or(|sample| sample.scan_activity.is_none())
                })
                .cloned()
                .collect(),
            _ => Vec::new(),
        };
        let chunk = next_rest_chunk(
            &RestPosition {
                universe_cursor: self.scan.cursor,
                overflow_cursor: self.overflow_cursor,
                last_walk_ms: self.last_metadata_scan,
            },
            u.instruments.len(),
            overflow.len(),
            scan_batch,
            now,
            live_feed.map_or(0, |settings| settings.metadata_stale_ms),
        );
        let instruments = match chunk {
            RestChunk::Universe { start, end } => u.instruments[start..end].to_vec(),
            RestChunk::Overflow { start, end } => overflow[start..end].to_vec(),
        };
        self.scan
            .ranking
            .retain(|(_, _, at)| now - *at <= ranking_window);
        self.quote_reads.request(
            ReadKind::Scanner {
                metadata_only: live_feed.is_some(),
                chunk,
            },
            instruments,
        )
    }

    fn option_depth_read(&mut self, now: i64) -> Result<()> {
        if !self.option_instruments.is_empty()
            && now - self.last_option_depth >= OPTION_CHAIN_POLL_MS
            && !self.quote_reads.pending(ReadKind::Options)
        {
            self.quote_reads
                .request(ReadKind::Options, self.option_instruments.clone())?;
            self.last_option_depth = now;
        }
        Ok(())
    }

    /// Rank the entire dated universe before truncating prospects.
    fn rank(&mut self, u: &Universe, now: i64) -> Result<()> {
        let c = &self.config;
        let discovery = self
            .event_config
            .as_ref()
            .and_then(|cfg| cfg.discovery.as_ref());
        let scan_started = std::time::Instant::now();
        if let Some(settings) = discovery {
            let rank_now = millis();
            let projection = super::super::super::discovery::project(
                &self.scan,
                &u.instruments,
                settings,
                rank_now,
            );
            let mut rank_shortlist = None;
            if settings.prefilter.enabled {
                self.prefilter_status = Some(prefilter_shortlist(
                    &self.scan,
                    &u.instruments,
                    settings,
                    rank_now,
                    &mut self.prefilter_previous,
                ));
                rank_shortlist = Some(&self.prefilter_previous);
            } else {
                self.prefilter_previous.clear();
                self.prefilter_status = None;
            }
            self.shadow_scorer.evaluate(
                settings,
                &self.scan,
                &u.instruments,
                rank_now,
                rank_shortlist,
            );
            super::super::super::strategy_results::record_results(
                settings,
                &projection,
                &self.scan,
                &book_binding(c)?,
            )?;
            let minute_returns = self
                .feature_store
                .lock()
                .map_err(|_| Fail::new("feature_store_lock"))?
                .market_minute_returns(settings.feature_store.min_instruments);
            self.shadow_selection.evaluate(
                settings,
                &self.scan,
                now,
                projection["fresh_count"].as_u64().unwrap_or(0) == 0,
                &minute_returns,
            );
            let live_ranking = self.shadow_selection.live_ranking(
                settings,
                &self.scan,
                &u.instruments,
                &projection,
                rank_now,
            );
            let projection = match live_ranking.as_ref() {
                Some(live) => super::super::super::discovery::project_with_live(
                    &self.scan,
                    &u.instruments,
                    settings,
                    rank_now,
                    Some(live),
                ),
                None => projection,
            };
            if let Some(agent) = self.agent.as_ref() {
                self.live_ranking = super::super::super::agent::service::ranking(&projection);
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
                "scan_latency_ms":scan_started.elapsed().as_secs_f64() * 1000.0,
                "instruments_scanned":u.instruments.len(),
                "eligible":projection["eligible_count"],
                "stale":projection["stale_count"]
            });
            self.depth_candidates = super::super::super::discovery::candidates(&projection);
            checkpoint_scanner(&self.db, &self.scan)?;
        }
        if discovery.is_none() && self.strategy.is_some() {
            self.depth_candidates = crate::runtime::strategy::prospects(&self.scan, now, 20)?
                .into_iter()
                .map(|prospect| (prospect.key, Some(prospect.score)))
                .collect();
        }
        Ok(())
    }

    /// Order-book depth for the leading candidates the book does not hold.
    fn depth_read(&mut self, now: i64, settings: &market_feed::Settings) -> Result<()> {
        let held_keys = self
            .p
            .positions
            .keys()
            .map(String::as_str)
            .collect::<BTreeSet<_>>();
        let shortlist_keys = self
            .strategy_inputs
            .selection()
            .iter()
            .map(String::as_str)
            .filter(|key| !held_keys.contains(key))
            .filter(|key| {
                !self.full_strategy_depth()
                    || !self
                        .scan
                        .samples
                        .get(*key)
                        .and_then(|sample| sample.executable.as_ref())
                        .is_some_and(|quote| {
                            quote.fresh(now, nivra_core::market::MAX_FINANCIAL_AGE_MS)
                        })
            })
            .collect::<Vec<_>>();
        // The tape shares this read: one request whatever its key count, so
        // only the batch and request key limits bound it, never the shortlist.
        let cap = settings
            .rest_batch_size
            .min(self.config.quote_keys.max_keys)
            .max(shortlist_keys.len());
        let (keys, dropped) = self.tape.batch(&shortlist_keys, &held_keys, cap);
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

    /// Journal a stretch the research tape could not cover.
    pub(super) fn tape_gap(&mut self, now: i64, reason: &str, dropped: usize) -> Result<()> {
        let body = serde_json::json!({"reason":reason,"watched":self.tape.len(),"dropped":dropped});
        persist(
            &mut self.db,
            &self.config,
            &self.p,
            now,
            None,
            Some(&body.to_string()),
            QUOTE_TAPE_GAP_EVENT,
        )
    }

    pub(super) fn clear_read_block(&mut self, freshness: i64) -> Result<()> {
        let now = millis();
        let fresh = self.last_fresh_receipt.is_some_and(|at| {
            now.checked_sub(at)
                .is_some_and(|age| (0..=freshness).contains(&age))
        });
        if fresh
            && self.read_failure.is_none()
            && !self.p.stopped
            && !self.p.halted
            && !self.p.closed
        {
            redecision::clear_transient_read_block(&mut self.db, &self.config)?;
        }
        Ok(())
    }
}
