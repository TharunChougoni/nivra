//! Alerts, planner status and the published dashboard view.
use super::*;
use crate::runtime::file_stamp::{Cached, FileStamp};

pub(super) mod build;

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
            self.stale_mark_alerted.clear();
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

    /// The book-wide entry gate. Only registered strategy runs open risk.
    pub(super) fn entry_status(&self) -> &'static str {
        if self.p.halted {
            "risk_halted_protective_exits_only"
        } else if self.p.stopped {
            "operator_stopped"
        } else if !self.runs.is_empty() {
            "strategy_execution_active"
        } else {
            "strategy_execution_off"
        }
    }

    /// The scanner projection for the dashboard. The last rank's projection
    /// is reused while a newer rank is on the worker or it is no older than
    /// two rank intervals (the worker may land a pass late); only a quiet
    /// ranker gets a fresh projection, built from a scanner copy off this
    /// thread, so ages never freeze.
    fn discovery_snapshot(&self) -> Option<build::Discovery> {
        let settings = self
            .event_config
            .as_ref()
            .and_then(|cfg| cfg.discovery.as_ref())?;
        self.universe.as_ref()?;
        let now = millis();
        Some(match &self.discovery_projection {
            Some((at, projection))
                if self.rank_worker.busy()
                    || (0..=self.rank_interval().saturating_mul(2))
                        .contains(&now.saturating_sub(*at)) =>
            {
                build::Discovery::Ranked(Arc::clone(projection))
            }
            _ => build::Discovery::Project(Box::new(build::ProjectDiscovery {
                scan: self.scan.clone(),
                settings: settings.clone(),
                now,
            })),
        })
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
    /// no [`Transition`] publishes nothing. This thread only captures a
    /// [`build::Snapshot`]; the summary publisher thread builds the view.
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
        if self.p.halted {
            status = "risk_halted_protective_exits_only".into();
        }
        let entry_status = self.entry_status();
        if active && !self.p.halted && !self.p.stopped {
            status = entry_status.to_owned();
        }
        let discovery = self.discovery_snapshot();
        let completed_at_ms = millis();
        self.loop_generation = self
            .loop_generation
            .checked_add(1)
            .ok_or_else(|| Fail::new("controller_loop_generation_exhausted"))?;
        let options_run = self.options_run_status()?;
        self.options_strategy_status = options_run.head();
        let cash_run = self.runs.get(&SleeveId::CashIntraday).map(|run| {
            let mut status = run.status();
            status.head["coverage"] = self.strategy_inputs.coverage(
                &self.scan,
                completed_at_ms,
                self.full_strategy_depth(),
            );
            status
        });
        let c = &self.config;
        let snapshot = build::Snapshot {
            sampled_at_ms: now,
            completed_at_ms,
            day,
            interval_ms,
            loop_generation: self.loop_generation,
            config: Arc::clone(&self.config),
            p: self.p.clone(),
            equity: self.p.equity().ok(),
            equity_series: Arc::clone(&self.equity_series),
            status,
            session_active: active,
            entry_status,
            history_admitted,
            research_context_unavailable,
            planner: self.event_config.as_ref().map(|cfg| build::Planner {
                research_tools: cfg.research_tools.clone(),
                options_policy: cfg.sleeve_policy(SleeveId::Options).ok(),
            }),
            universe: self.universe.clone(),
            discovery,
            ranking: self.scan.ranking.iter().take(10).cloned().collect(),
            statuses: build::Statuses {
                feed: self.feed_health.clone(),
                options: self.option_status.clone(),
                research_tasks: self.research_tasks_status.clone(),
                retention: self.retention_status.clone(),
                readiness: self.readiness_status.clone(),
                history: self.history_status.clone(),
                archive: self.archive_status(),
                scan_telemetry: self.scan_telemetry.clone(),
                index_feeds: (c.index_feeds.enabled || self.derivatives_context.is_some()).then(
                    || {
                        super::market_context(
                            &self.index_context,
                            self.derivatives_context.as_ref(),
                        )
                    },
                ),
                read_failure: self.read_failures.trading().map(str::to_owned),
                read_failures: self.read_failures.by_lane().clone(),
                agent: self
                    .agent
                    .as_ref()
                    .map(|agent| (agent.status(), agent.research_loop_status())),
            },
            cash_run,
            options_run,
            latency: self.latency.totals(),
            feature_store: Arc::clone(&self.feature_store),
            instrument_catalog: Arc::clone(&self.instrument_catalog),
        };
        let builder = Arc::clone(&self.view_builder);
        web::publish_built_summary(
            &self.view,
            Some(&c.directory),
            Box::new(move || {
                builder
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .view(snapshot)
            }),
        );
        Ok(interval_ms)
    }
}

pub(in crate::runtime) fn risk_status(p: &Portfolio, now: i64) -> Result<serde_json::Value> {
    let mode = p.risk_mode().as_str();
    let Some(report) = p.risk_snapshot(now)?.or_else(|| p.risk_report.clone()) else {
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
        "latches": report.latches,
    }))
}
