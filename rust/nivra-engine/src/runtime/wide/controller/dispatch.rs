//! Deadlines, session phases, and reply dispatch.
use super::latency::Stage;
use super::*;
use std::time::Instant;

/// A phase or pass slower than this is recorded as `pass_slow`, so a
/// watchdog restart has the phase that stalled in the diagnostics.
const SLOW_PASS: Duration = Duration::from_secs(10);

/// Times one controller pass phase by phase.
struct PassTimer<'a> {
    directory: &'a std::path::Path,
    started: Instant,
    phase_started: Instant,
    reported: bool,
}

impl<'a> PassTimer<'a> {
    fn start(directory: &'a std::path::Path) -> Self {
        let now = Instant::now();
        Self {
            directory,
            started: now,
            phase_started: now,
            reported: false,
        }
    }

    /// Close the phase that just ran and return its duration; record it in
    /// the diagnostics when it was slow.
    fn phase(&mut self, phase: &str) -> Duration {
        let now = Instant::now();
        let elapsed = now - std::mem::replace(&mut self.phase_started, now);
        if elapsed > SLOW_PASS {
            self.reported = true;
            diagnostics::note(
                self.directory,
                millis(),
                "pass_slow",
                serde_json::json!({"phase":phase,"ms":elapsed.as_millis()}),
            );
        }
        elapsed
    }

    /// Record a slow pass whose phases were each fast enough.
    fn finish(self) {
        let elapsed = self.started.elapsed();
        if elapsed > SLOW_PASS && !self.reported {
            diagnostics::note(
                self.directory,
                millis(),
                "pass_slow",
                serde_json::json!({"phase":"pass","ms":elapsed.as_millis()}),
            );
        }
    }
}

impl Controller {
    pub(super) fn time_until_due(&self) -> Duration {
        let now = millis();
        let maintenance =
            Duration::from_millis(self.next_maintenance.saturating_sub(now).max(0) as u64);
        if self.active {
            self.trade_wait(now)
                .map_or(maintenance, |d| maintenance.min(d))
        } else {
            maintenance
        }
    }

    /// Trade on a completion or deadline. Run dashboard and session work on
    /// their own cadence even while the screening feed is busy.
    pub(super) fn tick(&mut self, events: &Events) -> Result<Flow> {
        let now = millis();
        if self.stopping.load(Ordering::Relaxed) {
            return Ok(Flow::Stopped { at: now });
        }
        let maintenance = now >= self.next_maintenance;
        let prepared = events.contains(ControllerEvent::Preparation);
        let trading_due = self.active
            && (events.has_trading_work() || self.trade_wait(now).is_some_and(|d| d.is_zero()));
        if !maintenance && !prepared && !trading_due {
            return Ok(Flow::Continue);
        }
        let t = Now {
            now,
            day: local(now).date_naive(),
            m: minute(now),
        };
        let directory = self.config.directory.clone();
        let mut timer = PassTimer::start(&directory);
        if !maintenance {
            if self.active {
                self.trade_session(t, events, false)?;
                let elapsed = timer.phase("trade_session");
                self.latency.record(Stage::TradeSession, elapsed);
            }
            if prepared {
                self.prepare_universe(t)?;
                self.prepare_options(t)?;
                self.prepare_swing_plan(t)?;
                let elapsed = timer.phase("prepare");
                self.latency.record(Stage::Prepare, elapsed);
                self.drain_pushed()?;
            }
            timer.finish();
            return Ok(Flow::Continue);
        }

        // Before any pass that can refuse an uncovered date: the notice that the
        // loaded calendar has run out must be queued by the pass that first
        // meets it, not lost with the pass's failure.
        self.emit_calendar_coverage(t)?;
        self.active = self.session_active(t)?;
        let active = self.active;
        self.track_feed_activity(now, active);
        timer.phase("session_state");
        // The desk's pending decisions, before this pass trades on them.
        self.apply_desk_decisions(now);
        let desk_decisions = timer.phase("desk_decisions");
        if active {
            self.trade_session(t, events, true)?;
            let elapsed = timer.phase("trade_session");
            self.latency.record(Stage::TradeSession, elapsed);
        }
        self.record_archive_gaps(now)?;
        timer.phase("archive_gaps");
        let session_end_ms = session_end_ms(&self.config);
        let research_context_unavailable = self.event_config.is_some() && session_end_ms.is_none();
        if research_context_unavailable {
            self.research_tasks_status = serde_json::json!({
                "status":"unavailable",
                "reason":"controller_session_end_unavailable",
                "action":"none"
            });
        }
        self.prepare_universe(t)?;
        self.prepare_options(t)?;
        self.prepare_swing_plan(t)?;
        let elapsed = timer.phase("prepare");
        self.latency.record(Stage::Prepare, elapsed);
        // Slow phases follow; between them the fast path commits pushed
        // depth and calls strategies (see `fast_trade`).
        self.drain_pushed()?;
        self.prepare_history(t)?;
        self.check_readiness(t);
        let elapsed = timer.phase("history_and_readiness");
        self.latency.record(Stage::HistoryAndReadiness, elapsed);
        self.drain_pushed()?;
        let mut status = if self.universe.is_some() {
            "sleeping_until_configured_session"
        } else {
            "sleeping_waiting_for_d1_universe"
        }
        .to_owned();
        let history_admitted = self.history_admitted();
        if let Some(closed) = self.close_session(t)? {
            status = closed;
        }
        timer.phase("close_session");
        self.owner_research(now, research_context_unavailable);
        timer.phase("research_tasks");
        let agent_now = millis();
        self.agent_tick(
            Now {
                now: agent_now,
                day: local(agent_now).date_naive(),
                m: minute(agent_now),
            },
            active
                && history_admitted
                && self.universe.is_some()
                && self.read_failures.trading().is_none(),
            history_admitted && self.universe.is_some() && self.read_failures.trading().is_none(),
        );
        let elapsed = timer.phase("agent");
        self.latency.record(Stage::Agent, elapsed + desk_decisions);
        self.drain_pushed()?;
        // Outside every ledger write, and before a rollover moves the book.
        self.flush_latency(millis(), false);
        if t.day > self.config.session {
            let advance = self.rollover(t)?;
            timer.phase("rollover");
            match advance {
                Advance::Adopted => {
                    timer.finish();
                    return Ok(Flow::Continue);
                }
                Advance::Idle(idle) => status = idle.to_owned(),
            }
        }
        if self.p.stopped {
            status = "stopped_operator_review_required".to_owned();
        }
        self.emit_transitions(t, active)?;
        self.note_health(now);
        let interval_ms = self.publish(
            t,
            status,
            active,
            history_admitted,
            research_context_unavailable,
        )?;
        let elapsed = timer.phase("publish");
        self.latency.record(Stage::Publish, elapsed);
        timer.finish();
        self.next_maintenance = [
            millis().saturating_add(interval_ms as i64),
            session_minute_ms(&self.config, self.config.history_preparation_start_minute)
                .unwrap_or(0),
            session_minute_ms(&self.config, self.config.execution.session_start_minute)
                .unwrap_or(0),
            session_end_ms.unwrap_or(0),
        ]
        .into_iter()
        .filter(|deadline| *deadline > now)
        .min()
        .expect("maintenance interval positive");
        Ok(Flow::Continue)
    }
}
