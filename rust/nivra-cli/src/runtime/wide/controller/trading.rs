//! In-session market reads, scanning, ranking and depth reads.
use super::*;

use super::quotes::ReadKind;
use crate::runtime::controller_events::{Event as ControllerEvent, Events};

const QUOTE_POLL_MS: i64 = 2000;
/// Minimum interval between proactive REST protection reads for quiet holdings.
const HELD_POLL_MS: i64 = 1000;
/// Proactively refresh a held position over REST once its last mark or pushed
/// quote reaches this age, before it crosses `MAX_FINANCIAL_AGE_MS` (2000 ms).
const HELD_REFRESH_LEAD_MS: i64 = 1200;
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
                    && self.read_failures.trading().is_none()
                    && !self.quote_reads.pending(ReadKind::Plan),
                self.last_plan_read,
                QUOTE_POLL_MS,
            );
            include(
                !self.quote_reads.pending(ReadKind::Scanner {
                    metadata_only: false,
                }),
                self.last_scan,
                self.scan_interval(),
            );
            include(
                !self.option_instruments.is_empty()
                    && (!self.feed_full_live || !self.feed_chain_silent.is_empty())
                    && !self.quote_reads.pending(ReadKind::Options),
                self.last_option_read,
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
                    !self.quote_reads.pending(ReadKind::Depth) && self.depth_rest_wanted(),
                    self.last_depth,
                    settings.depth_poll_ms,
                );
            }
        }
        let reads = at.map(|at| Duration::from_millis(at.saturating_sub(now).max(0) as u64));
        let workers = [&self.strategy, &self.option_strategy]
            .into_iter()
            .flatten()
            .filter(|run| (!self.p.halted && self.universe.is_some()) || run.has_call())
            .map(|run| run.time_until_due(now));
        reads.into_iter().chain(workers).min()
    }

    pub(super) fn service_strategy_reply(&mut self, now: i64, changed: bool) -> Result<()> {
        self.commit_pushed_depth()?;
        self.commit_protection()?;
        self.protection_read(now)?;
        let buy_gate = self.buy_gate();
        for run in [&mut self.strategy, &mut self.option_strategy]
            .into_iter()
            .flatten()
        {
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
            self.observe_options()?;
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
                feed_settings.is_some() && !feed_fallback,
            )?;
        }
        self.option_depth_read(now)?;
        if rank_due {
            self.rank(&u, now)?;
            self.last_rank = now;
        }
        self.reconcile_strategy_inputs(now, rank_due)?;
        self.observe_strategy()?;
        self.observe_options()?;
        if let Some(settings) = feed_settings.as_ref()
            && self.depth_rest_wanted()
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
                        // Pin positions from the opening book on socket B.
                        let held: Vec<_> = self
                            .p
                            .positions
                            .values()
                            .map(|position| position.instrument.clone())
                            .collect();
                        worker.set_full_demand(market_feed::Demand {
                            held: &held,
                            extra_shadow_slots: 0,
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
                let mut snapshot = worker.snapshot()?;
                note_feed_health(&self.feature_store, snapshot.now, !snapshot.fallback);
                self.feed_health = snapshot.health;
                self.feed_full_live = snapshot.full_live;
                self.feed_carried = snapshot.carried;
                let depth = self.depth_health(settings);
                self.feed_health["depth"] = depth;
                self.feed_chain_silent = snapshot.chain_silent.clone();
                feed_fallback = snapshot.fallback;
                if now - self.last_rank >= settings.tick_ms
                    || self.strategy_promotion_at(now).is_some_and(|at| now >= at)
                {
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
                    if chain_moved && let Some(run) = &mut self.option_strategy {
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
        if now - self.last_protection_read >= HELD_POLL_MS
            && !self.p.positions.is_empty()
            && !self.quote_reads.pending(ReadKind::Held)
        {
            // A holding that received a pushed quote recently is already
            // protected by `commit_pushed_depth`; a REST read would only spend
            // the shared read quota. Once a quiet holding's pushed quote or
            // recorded mark ages past `HELD_REFRESH_LEAD_MS` (before the 2 s
            // financial ceiling), proactively refresh it over REST so quiet
            // holdings do not block new sleeve entries. An option expiring
            // today always keeps the read: only the held read may flatten it.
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
            let held: Vec<_> = self
                .p
                .positions
                .values()
                .filter(|p| {
                    expiring(&p.instrument.key)
                        || now.saturating_sub(p.marked_at) >= HELD_REFRESH_LEAD_MS
                        || crate::runtime::strategy::selection::executable(
                            &self.scan,
                            &p.instrument.key,
                            now,
                        )
                        .is_none_or(|q| now.saturating_sub(q.receipt) >= HELD_REFRESH_LEAD_MS)
                })
                .map(|p| p.instrument.clone())
                .collect();
            if !held.is_empty() {
                self.quote_reads.request(ReadKind::Held, held)?;
                self.last_protection_read = now;
            }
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

    pub(in crate::runtime::wide) fn plan_read(
        &mut self,
        history_admitted: bool,
        now: i64,
    ) -> Result<()> {
        let c = &self.config;
        if history_admitted
            && self.read_failures.trading().is_none()
            && !self.p.halted
            && now - self.last_plan_read >= QUOTE_POLL_MS
            && !self.quote_reads.pending(ReadKind::Plan)
        {
            self.last_plan_read = now;
            let Some(plan) = redecision::active_plan(&self.db, c)? else {
                return Ok(());
            };
            let decision = plan["decision_id"]
                .as_str()
                .ok_or("planner_saved_plan_invalid")?
                .to_owned();
            let actions: Vec<planner::Verdict> = serde_json::from_value(plan["verdicts"].clone())?;
            let mut pending = Vec::new();
            for a in actions {
                let done: bool = self.db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM planner_action WHERE decision=? AND idx=?)",
                    rusqlite::params![decision, a.index as i64],
                    |r| r.get(0),
                )?;
                if !done {
                    pending.push(a);
                }
            }
            // A saved action trades only on the session's dated master. A
            // suspended key, a key with no terms, or a plan sized on another
            // day's tick is refused by name here, before a quote is read.
            ensure_actions(&self.db)?;
            let authority = self.universe.as_deref().and_then(Universe::authority);
            let mut actionable = Vec::new();
            for verdict in pending {
                let Some(action) = &verdict.action else {
                    actionable.push(verdict);
                    continue;
                };
                let refusal = crate::runtime::wide::authority_refusal(
                    authority,
                    c.session,
                    &plan,
                    &action.instrument_key,
                );
                let Some(code) = refusal else {
                    actionable.push(verdict);
                    continue;
                };
                self.db.execute(
                    "INSERT INTO planner_action VALUES(?,?,?)",
                    rusqlite::params![decision, verdict.index as i64, code],
                )?;
                self.db.execute(
                    "INSERT INTO planner_refusal VALUES(?,?,?)",
                    rusqlite::params![decision, verdict.index as i64, code],
                )?;
            }
            let actions = actionable;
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

    /// The REST chain read. While socket B streams the chain this covers only
    /// the strikes it has not touched inside the executable bound, so one
    /// silent strike is read on its own instead of the whole chain going REST.
    fn option_depth_read(&mut self, now: i64) -> Result<()> {
        let keys = self
            .option_instruments
            .iter()
            .filter(|instrument| {
                !self.feed_full_live || self.feed_chain_silent.contains(&instrument.key)
            })
            .cloned()
            .collect::<Vec<_>>();
        if !keys.is_empty()
            && now - self.last_option_read >= OPTION_CHAIN_POLL_MS
            && !self.quote_reads.pending(ReadKind::Options)
        {
            self.quote_reads.request(ReadKind::Options, keys)?;
            self.last_option_read = now;
        }
        Ok(())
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

    /// Order-book depth for the keys no socket carries. Socket B streams Full
    /// depth for held names, the shortlist, the research tape and the chain,
    /// so a key it carries is not read here: its depth is the pushed frame,
    /// with that frame's original receipt (#53). REST covers only the
    /// unstreamed tail — a key over the socket's budget, or every key while
    /// the socket is down or not configured.
    fn depth_read(&mut self, now: i64, settings: &market_feed::Settings) -> Result<()> {
        let (keys, dropped) = self.rest_depth_keys(settings);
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

    /// The keys one REST depth read covers: the shortlist first, then the
    /// research tape's watched names, minus every name the book holds or the
    /// live socket carries.
    pub(in crate::runtime::wide) fn rest_depth_keys(
        &self,
        settings: &market_feed::Settings,
    ) -> (Vec<&str>, usize) {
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
            .collect::<Vec<_>>();
        // The tape shares this read: one request whatever its key count, so
        // only the batch and request key limits bound it, never the shortlist.
        let cap = settings
            .rest_batch_size
            .min(self.config.quote_keys.max_keys)
            .max(shortlist_keys.len());
        self.tape
            .batch(&shortlist_keys, &held_keys, &self.feed_carried, cap)
    }

    /// True when some key still needs the REST depth read. A key the live
    /// socket carries reads its depth from the pushed frame.
    pub(in crate::runtime::wide) fn depth_rest_wanted(&self) -> bool {
        let uncovered =
            |key: &String| !self.p.positions.contains_key(key) && !self.feed_carried.contains(key);
        self.strategy_inputs.selection().iter().any(uncovered) || self.tape.watched().any(uncovered)
    }

    /// Where executable depth comes from now, and how much of it the REST poll
    /// still covers. A silent carried key is reported by `key_health` under its
    /// family rather than declared a dead market, and a silent chain strike
    /// keeps its own per-key read (`sockets.full.chain_silent`).
    pub(in crate::runtime::wide) fn depth_health(
        &self,
        settings: &market_feed::Settings,
    ) -> serde_json::Value {
        let (keys, dropped) = self.rest_depth_keys(settings);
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
            && self.read_failures.trading().is_none()
            && !self.p.stopped
            && !self.p.halted
            && !self.p.closed
        {
            redecision::clear_transient_read_block(&mut self.db, &self.config)?;
        }
        Ok(())
    }
}
