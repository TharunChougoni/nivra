//! Alerts, planner status and the published dashboard view.
use super::*;
use crate::runtime::file_stamp::{Cached, FileStamp};

/// Least time a held mark stays stale before the operator hears about it.
const HELD_STALE_ALERT_MS: i64 = 30_000;

/// Least time between two published views while nothing in [`Transition`]
/// changed. A pass that comes sooner skips building the view.
const PUBLISH_MIN_MS: i64 = 1_000;

/// What the dashboard shows at once: the status line, the book's flags, its
/// trades and positions, read and archive health, and the lanes' state. Any
/// other change waits out [`PUBLISH_MIN_MS`].
#[derive(PartialEq)]
pub(super) struct Transition {
    status: String,
    flags: [bool; 3],
    fills: usize,
    positions: usize,
    read_failures: BTreeMap<&'static str, String>,
    archive_degraded: bool,
    agent: Option<serde_json::Value>,
}

/// When the last view was published, and the transition state it showed.
#[derive(Default)]
pub(super) struct PublishThrottle {
    last: Option<(i64, Transition)>,
}

impl PublishThrottle {
    /// Whether a view showing `transition` at `now` should be published.
    fn due(&mut self, now: i64, transition: Transition) -> bool {
        let due = self.last.as_ref().is_none_or(|(at, shown)| {
            *shown != transition || now.saturating_sub(*at) >= PUBLISH_MIN_MS
        });
        if due {
            self.last = Some((now, transition));
        }
        due
    }
}

/// Files the dashboard view reads on every pass, parsed again only after they
/// change.
#[derive(Default)]
pub(super) struct ViewReads {
    spend: crate::runtime::agent::lanes::SpendReader,
    research_library: Cached<(String, [Option<FileStamp>; 2]), serde_json::Value>,
    transport: crate::alert::TransportReader,
}

impl Controller {
    /// The archive writer's own state, never inferred from a missing reference.
    fn archive_status(&self) -> serde_json::Value {
        match (&self.archive, &self.archive_degraded) {
            (_, Some(degraded)) => serde_json::json!({
                "status":"degraded",
                "reason":degraded.reason,
                "since_ms":degraded.since,
            }),
            (Some(_), None) => serde_json::json!({"status":"writing"}),
            (None, None) => serde_json::json!({
                "status":"unavailable",
                "reason":"archive_writer_not_started",
            }),
        }
    }

    /// One notice per loaded calendar: inside the warning horizon, and again
    /// once the coverage end has passed. A pass that meets an uncovered date
    /// fails before its own book work, so this runs first and the notice is
    /// durable before that failure.
    pub(super) fn emit_calendar_coverage(&mut self, t: Now) -> Result<()> {
        let c = &self.config;
        let coverage = c.calendar_coverage_at(t.day)?;
        let session = c.session;
        if let Some((event, key)) = super::super::alerts::calendar_coverage_notice(&coverage)
            && self.calendar_alerted.as_ref() != Some(&key)
        {
            self.alerts.emit(
                event,
                session,
                serde_json::json!({
                    "source":coverage.source,
                    "covered_from":coverage.covered_from,
                    "covered_to":coverage.covered_to,
                    "current_operational_date":coverage.current_operational_date,
                    "days_remaining":coverage.days_remaining,
                    "expiry_warning_days":coverage.expiry_warning_days,
                    "expiry_warning_basis":coverage.expiry_warning_basis,
                    "update_prerequisite":coverage.update_prerequisite,
                }),
            );
            self.calendar_alerted = Some(key);
        }
        Ok(())
    }

    pub(super) fn emit_transitions(&mut self, t: Now, active: bool) -> Result<()> {
        let Now { now, day, m } = t;
        let c = &self.config;
        if self.p.halted && !self.halt_seen {
            self.alerts.emit(
                Event::Halt,
                c.session,
                serde_json::json!({"closed":self.p.closed,"open_unresolved":self.p.positions.len()}),
            );
        }
        self.halt_seen = self.p.halted;
        if self.p.stopped && !self.stop_seen {
            self.alerts.emit(
                Event::Stop,
                c.session,
                serde_json::json!({"closed":self.p.closed,"open_unresolved":self.p.positions.len(),"operator_stopped":true,"halted":self.p.halted}),
            );
        }
        self.stop_seen = self.p.stopped;
        if day > c.session && c.is_trading_day(day)? && !self.rollover_seen {
            let missed = rollover::preview(c, now)
                .ok()
                .is_some_and(|v| v["status"] == "missed_preopen_idle");
            self.alerts.emit(
                if missed {
                    Event::MissedPreopen
                } else {
                    Event::RolloverBlocked
                },
                day,
                serde_json::json!({"previous_session":c.session}),
            );
            self.rollover_seen = true;
        }
        // The provider's own segment phase is an operational guard, not calendar
        // evidence. A disagreement is reported once per episode; the reviewed
        // holiday list is never edited from the feed, because a provider bug
        // must not create or erase an exchange session.
        let provider = self.feed_health["market_status"]["segments"]["NSE_EQ"].as_str();
        let calendar_open = nivra_core::time::Timestamp::from_epoch_millis(now)
            .ok()
            .and_then(|at| c.calendar_at(day).ok()?.is_open(at).ok());
        let mismatch = provider
            .zip(calendar_open)
            .and_then(|(phase, open)| super::super::alerts::market_status_mismatch(phase, open));
        if mismatch != self.market_status_alerted {
            if let Some(reason) = mismatch {
                self.alerts.emit(
                    Event::MarketStatusMismatch,
                    c.session,
                    serde_json::json!({
                        "segment":"NSE_EQ",
                        "provider_status":provider,
                        "calendar_open":calendar_open,
                        "observed_at_ms":now,
                        "reason":reason,
                    }),
                );
            }
            self.market_status_alerted = mismatch;
        }
        if active {
            let receipt = self.last_fresh_receipt;
            // Start counting at today's configured open (or the first active pass
            // after a late start or restart), never count overnight.
            let open = now - i64::from(m.saturating_sub(c.execution.session_start_minute)) * 60_000;
            let since = self.stale_since.get_or_insert(now);
            if let Some(receipt) = receipt
                .filter(|r| *r >= open && *r + nivra_core::market::MAX_FINANCIAL_AGE_MS > *since)
            {
                *since = receipt + nivra_core::market::MAX_FINANCIAL_AGE_MS;
                self.stale_seen = false;
            } else if now - *since > i64::from(c.alert_stale_minutes) * 60_000 && !self.stale_seen {
                self.alerts.emit(
                    Event::StaleFeed,
                    c.session,
                    serde_json::json!({"stale_minutes":c.alert_stale_minutes}),
                );
                self.stale_seen = true;
            }
            self.alert_stale_held_marks(now);
        } else {
            self.stale_since = None;
            self.stale_seen = false;
        }
        let disk = self.config.disk_space_health();
        if let Some(episode) = self.low_disk_tracker.observe(&disk) {
            self.alerts.emit(
                Event::LowDiskSpace,
                self.config.session,
                serde_json::json!({
                    "episode": episode,
                    "available_bytes": disk.available_bytes,
                    "total_bytes": disk.total_bytes,
                    "available_percent": disk.available_percent,
                    "min_free_bytes": disk.min_free_bytes,
                    "min_free_percent": disk.min_free_percent,
                }),
            );
        }
        Ok(())
    }

    /// One notice per held instrument per stale episode. An illiquid name on
    /// the LTPC stream goes stale for seconds at a time all session, so the
    /// notice waits for a mark that stays old and clears when it ticks again.
    fn alert_stale_held_marks(&mut self, now: i64) {
        if self.p.stopped || self.p.closed {
            return;
        }
        let stale = self.p.stale_marks(now);
        let stale_keys = stale
            .iter()
            .map(|mark| mark.instrument_key.as_str())
            .collect::<BTreeSet<_>>();
        self.stale_mark_alerted
            .retain(|key| stale_keys.contains(key.as_str()));
        for mark in stale {
            if mark.age_ms < HELD_STALE_ALERT_MS
                || !self.stale_mark_alerted.insert(mark.instrument_key.clone())
            {
                continue;
            }
            self.alerts.emit(
                Event::HeldQuoteStale,
                self.config.session,
                serde_json::json!({
                    "instrument_key":mark.instrument_key,
                    "sleeve":mark.sleeve.as_str(),
                    "mark_age_ms":mark.age_ms,
                    "max_age_ms":nivra_core::market::MAX_FINANCIAL_AGE_MS,
                }),
            );
        }
    }

    pub(super) fn refresh_planner_status(&mut self) -> Result<()> {
        let c = &self.config;
        let execution = match execution_projection(&self.db) {
            Ok(rows) => rows,
            Err(_) => {
                planner_incident(&mut self.db, c, &mut self.p, millis())?;
                Vec::new()
            }
        };
        if let Some(events) = match redecision::status(&self.db, c) {
            Ok(status) => status,
            Err(_) => {
                self.event_config = None;
                self.event_config_reason = Some("planner_authority_invalid");
                planner_incident(&mut self.db, c, &mut self.p, millis())?;
                Some(serde_json::json!({"status":"planner_authority_invalid_recovery_required"}))
            }
        } {
            self.planner_status = events;
        }
        self.planner_status["execution"] = serde_json::json!(execution);
        self.planner_status["nifty_options"] = self.option_status.clone();
        self.planner_status["authority"] = serde_json::json!("pi");
        self.planner_status["calls_used"] = serde_json::to_value(self.reads.spend.read(c))?;
        Ok(())
    }

    pub(super) fn entry_status(&self) -> &'static str {
        let c = &self.config;
        if self.p.halted {
            "risk_halted_protective_exits_only"
        } else if self.p.stopped {
            "operator_stopped"
        } else if self.planner_status["pending_attempt"].is_string() {
            "planning_no_new_entries"
        } else if redecision::active_plan(&self.db, c)
            .ok()
            .flatten()
            .is_some()
        {
            "model_plan_ready"
        } else if self.planner_status["status"].as_str() == Some(planner::NO_DECISION_WORK) {
            planner::NO_DECISION_WORK
        } else {
            "model_plan_unavailable_no_trades"
        }
    }

    /// The scanner projection for the dashboard. The last rank pass's
    /// projection is reused while it is no older than one rank interval; a
    /// quiet ranker gets a fresh projection, so ages never freeze.
    pub(super) fn discovery_status(&self) -> Option<serde_json::Value> {
        let settings = self
            .event_config
            .as_ref()
            .and_then(|cfg| cfg.discovery.as_ref())?;
        let u = self.universe.as_ref()?;
        let now = millis();
        let mut discovery_status = match &self.discovery_projection {
            Some((at, projection))
                if (0..=self.rank_interval()).contains(&now.saturating_sub(*at)) =>
            {
                Some(projection.clone())
            }
            _ => Some(super::super::super::discovery::project_with_live(
                &self.scan,
                &u.instruments,
                settings,
                now,
                self.shadow_selection.cached_live(),
            )),
        };
        if let Some(serde_json::Value::Object(health)) = discovery_status.as_mut()
            && let Some(telemetry) = self.scan_telemetry.as_object()
        {
            health.extend(telemetry.clone());
        }
        if let Some(status) = discovery_status.as_mut()
            && let Ok(store) = self.feature_store.lock()
        {
            status["feature_store"] = store.status();
        }
        if let (Some(status), Some(prefilter)) = (&mut discovery_status, &self.prefilter_status) {
            status["prefilter"] = prefilter.clone();
        }
        self.shadow_selection.attach(&mut discovery_status);
        self.shadow_scorer.attach(&mut discovery_status);
        discovery_status
    }

    /// The sleep before the next pass: the feed's tick while the session is
    /// active, at most two seconds, else the idle poll.
    fn pass_interval_ms(&self, active: bool) -> u64 {
        if !active {
            return self.config.idle_poll_interval_ms;
        }
        self.event_config
            .as_ref()
            .and_then(|c| c.discovery.as_ref())
            .and_then(|d| d.market_feed.as_ref())
            .map(|s| s.tick_ms.min(2000) as u64)
            .unwrap_or(2000)
    }

    /// Publish the dashboard view; returns the sleep before the next pass. A
    /// pass within [`PUBLISH_MIN_MS`] of the last published view that changes
    /// no [`Transition`] publishes nothing.
    pub(super) fn publish(
        &mut self,
        t: Now,
        mut status: String,
        active: bool,
        history_admitted: bool,
        research_context_unavailable: bool,
    ) -> Result<u64> {
        let Now { now, day, .. } = t;
        let interval_ms = self.pass_interval_ms(active);
        let transition = Transition {
            status: status.clone(),
            flags: [self.p.halted, self.p.stopped, self.p.closed],
            fills: self.p.fills.len(),
            positions: self.p.positions.len(),
            read_failures: self.read_failures.by_lane().clone(),
            archive_degraded: self.archive_degraded.is_some(),
            agent: self.agent.as_ref().map(|agent| agent.status()),
        };
        if !self.publish_throttle.due(millis(), transition) {
            return Ok(interval_ms);
        }
        self.refresh_planner_status()?;
        if self.p.halted {
            status = "risk_halted_protective_exits_only".into();
        }
        let entry_status = self.entry_status();
        if active && !self.p.halted && !self.p.stopped {
            status = entry_status.to_owned();
        }
        let discovery_status = self.discovery_status();
        let research_library = self.research_library();
        let c = &self.config;
        let oldest = discovery_status
            .as_ref()
            .and_then(|d| d["oldest_fresh_age_ms"].as_i64());
        let reasons = discovery_status
            .as_ref()
            .map(|d| d["screen_reasons"].clone())
            .unwrap_or_else(|| serde_json::json!({}));
        let scanned_count = discovery_status
            .as_ref()
            .and_then(|d| d["fresh_count"].as_u64())
            .unwrap_or(0);
        let equity = self.p.equity().ok();
        if let Some(equity) = equity
            && let Ok(mut series) = self.equity_series.lock()
            && let Err(error) = equity::sample(
                &self.db,
                self.config.session,
                &mut series,
                web::EquityCheckpoint {
                    at: now,
                    cash: &self.p.cash.to_string(),
                    equity: &equity.to_string(),
                    // The valuation is only as fresh as its oldest mark.
                    stale_marks: Some(self.p.stale_marks(now).len()),
                },
            )
        {
            eprintln!("{error}");
        }
        let initialization = serde_json::json!({"stage":if self.p.halted {"halted_requires_review"} else if !history_admitted {"waiting_for_history"} else if self.planner_status["pending_attempt"].is_string() {"pi_decision_in_progress"} else if entry_status=="model_plan_ready" {"model_initialized"} else {"waiting_for_initial_or_next_model_plan"},"paper_only":true,"financial_execution_requires_accepted_plan":true});
        let updater_status = crate::update::dashboard_status();
        let owner_activity = if self.event_config.is_some() {
            super::super::super::decision::activity_analytics(c, &self.p).ok()
        } else {
            None
        };
        if let Some(status) =
            super::super::super::instrument_display::status(&self.instrument_catalog)
        {
            self.display_catalog_status = status;
        }
        // One completion sample owns as_of_ms, the heartbeat and research
        // projections. Request time in the dashboard API never renews it.
        let completed_at_ms = millis();
        self.loop_generation = self
            .loop_generation
            .checked_add(1)
            .ok_or_else(|| Fail::new("controller_loop_generation_exhausted"))?;
        let research_context_status = research_context_status(research_context_unavailable);
        let options = self.option_strategy_status()?;
        let c = &self.config;
        let mut strategy_execution = match &self.strategy {
            Some(run) => {
                let mut status = run.status(&self.db, &self.p);
                status["coverage"] = self.strategy_inputs.coverage(
                    &self.scan,
                    completed_at_ms,
                    self.full_strategy_depth(),
                );
                status
            }
            None => serde_json::json!({"enabled":false}),
        };
        strategy_execution["options"] = options;
        let risk = risk_status(&self.p, completed_at_ms)?;
        let plan = redecision::active_plan(&self.db, c)?;
        let sleeves = sleeves::rows(
            &self.db,
            &self.p,
            completed_at_ms,
            &strategy_execution,
            &risk,
            entry_status,
            plan.as_ref(),
        )?;
        let mut v_json = serde_json::json!({"research_library":research_library,"instrument_display":self.display_catalog_status,"paper_only":true,"live_enabled":LIVE_ENABLED,"account":c.account,"authorized_session":c.session,"next_session_config":c.next_sessions(day)?,"policy":self.p.policy,"model_led":self.p.model_led,"strategy_decision":rollover::published_decision(c),"status":status,"as_of_ms":completed_at_ms,"universe_size":self.universe.as_ref().map(|u|u.instruments.len()),"universe_exclusions":self.universe.as_ref().map(|u|&u.exclusions),"security_ready":self.universe.is_some(),"scanned_count":scanned_count,"pending_count":self.universe.as_ref().map(|u|u.instruments.len().saturating_sub(scanned_count as usize)),"market_feed":self.feed_health,"oldest_scan_age_ms":oldest,"screen_reasons":reasons,"discovery":discovery_status,"ranking":self.scan.ranking.iter().take(10).collect::<Vec<_>>(),"capital":self.p.allocation()?,"sleeves":sleeves,"planner":self.planner_status,"nifty_options":self.option_status,"research_tasks":self.research_tasks_status,"activity_attribution":owner_activity,"retention":self.retention_status,"readiness":self.readiness_status,"history_preparation":self.history_status,"model_initialization":initialization,"model_status":"model-led","entry_status":entry_status,"realised_net_pnl_by_fill":self.p.realised_net_pnl(),"portfolio":self.p,"read_failure_reason":self.read_failures.trading(),"read_failures":self.read_failures.by_lane(),"market_archive":self.archive_status(),"fee_policy":format!("SIMULATION_ONLY: {}", serde_json::to_string(&self.p.costs.clone().ok_or("paper_costs_required")?)?),"updater":updater_status});
        if let Some(agent) = &self.agent {
            v_json["agent"] = agent.status();
            v_json["research_loop"] = agent.research_loop_status();
        }
        v_json["strategy_execution"] = strategy_execution;
        v_json["risk"] = risk;
        v_json["position_origins"] = serde_json::json!(
            self.p
                .positions
                .iter()
                .filter_map(|(key, position)| {
                    nivra_core::decision::position_origin(&self.p, position)
                        .map(|origin| (key, origin))
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        );
        // The summary reads these instead of parsing the portfolio again.
        v_json["portfolio_equity"] = serde_json::json!(equity.map(|equity| equity.to_string()));
        v_json["portfolio_stale_marks"] =
            serde_json::to_value(self.p.stale_marks(completed_at_ms))?;
        v_json["research_context"] = research_context_status;
        v_json["controller_heartbeat"] = super::super::super::operational_health::heartbeat(
            completed_at_ms,
            interval_ms,
            self.loop_generation,
        );
        v_json["operational_health"] = self.operational_health(day, completed_at_ms)?;
        let c = &self.config;
        if c.index_feeds.enabled || self.derivatives_context.is_some() {
            // Additive, non-tradeable index context; cash fields stay unchanged.
            v_json["index_feeds"] =
                super::market_context(&self.index_context, self.derivatives_context.as_ref());
        }
        *self.view.lock().map_err(|_| Fail::new("dashboard_lock"))? = v_json;
        super::super::super::web::publish_shared_summary(&self.view, Some(&c.directory));
        Ok(interval_ms)
    }

    fn research_library(&mut self) -> Option<serde_json::Value> {
        let cfg = self.event_config.as_ref()?;
        let c = &self.config;
        let ledger = crate::runtime::experiment_ledger::file_path(&c.directory);
        let key = serde_json::to_string(&cfg.research_tools)
            .ok()
            .zip(FileStamp::sqlite(&ledger));
        Some(self.reads.research_library.get(key, || {
            crate::runtime::experiment_ledger::research::library(c, cfg)
                .unwrap_or_else(|_| serde_json::json!({"status":"unavailable","reason":"original_research_library_unavailable","items":[],"activation_authorized":false}))
        }))
    }

    pub(super) fn operational_health(
        &mut self,
        day: NaiveDate,
        completed_at_ms: i64,
    ) -> Result<serde_json::Value> {
        let c = &self.config;
        let operational_health = super::super::super::operational_health::capture(
            completed_at_ms,
            c.calendar_coverage_at(day)?,
            self.reads
                .transport
                .read(&c.account, &c.session.to_string(), completed_at_ms),
            c.disk_space_health(),
        );
        Ok(serde_json::to_value(operational_health)?)
    }
}

pub(in crate::runtime) fn risk_status(p: &Portfolio, now: i64) -> Result<serde_json::Value> {
    let mode = p.risk_mode().as_str();
    let Some(report) = p.risk_snapshot(now)?.or(p.risk_report) else {
        return Ok(serde_json::json!({
            "enabled": false,
            "mode": mode,
        }));
    };
    Ok(serde_json::json!({
        "enabled": true,
        "mode": report.mode.as_str(),
        "coverage": report.coverage.as_str(),
        "baseline": report.baseline,
        "high_water": report.high_water,
        "daily_loss": report.daily_loss,
        "drawdown": report.drawdown,
        "latch": report.latch,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_steady_view_publishes_once_a_second_and_a_transition_at_once() {
        let state = |status: &str, fills| Transition {
            status: status.into(),
            flags: [false; 3],
            fills,
            positions: 0,
            read_failures: BTreeMap::new(),
            archive_degraded: false,
            agent: None,
        };
        let mut throttle = PublishThrottle::default();
        assert!(throttle.due(10_000, state("model_plan_ready", 0)));
        assert!(!throttle.due(10_400, state("model_plan_ready", 0)));
        // A fill is shown at once, and restarts the second.
        assert!(throttle.due(10_500, state("model_plan_ready", 1)));
        assert!(!throttle.due(11_400, state("model_plan_ready", 1)));
        assert!(throttle.due(11_450, state("operator_stopped", 1)));
        assert!(throttle.due(12_450, state("operator_stopped", 1)));
    }
}
