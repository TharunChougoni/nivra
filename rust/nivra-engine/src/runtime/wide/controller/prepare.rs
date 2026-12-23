//! Pre-open universe, option and history preparation.
use super::*;
use std::sync::mpsc::{Receiver, TryRecvError, sync_channel};

/// True when `spot` has moved close enough to the edge of `loaded`'s strike
/// ladder that the strategy's near-money strikes (`±STRIKES_NEAR`) risk losing
/// buffer on one side.
fn needs_strike_recenter(
    loaded: &options::OptionUniverse,
    spot: nivra_core::finance::Price,
) -> bool {
    let mut strikes: Vec<nivra_core::finance::Price> =
        loaded.contracts.iter().map(|c| c.strike).collect();
    strikes.sort();
    strikes.dedup();
    let buffer = options::strategy_view::STRIKES_NEAR + 2;
    if strikes.len() < buffer * 2 + 1 {
        return false;
    }
    let spot_val = spot.amount().to_f64();
    let atm = strikes
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            (a.amount().to_f64() - spot_val)
                .abs()
                .total_cmp(&(b.amount().to_f64() - spot_val).abs())
        })
        .map(|(i, _)| i)
        .unwrap_or(0);
    atm < buffer || atm + buffer >= strikes.len()
}

pub(super) struct Preparation<T>(Receiver<std::result::Result<T, String>>);

impl<T: Send + 'static> Preparation<T> {
    fn spawn(
        c: &Config,
        notify: Notify,
        work: impl FnOnce(&data::Client, &Config) -> Result<T> + Send + 'static,
    ) -> Result<Self> {
        let c = c.clone();
        let (tx, rx) = sync_channel(1);
        thread::Builder::new()
            .name("instrument-preparation".into())
            .spawn(move || {
                let result = data::Client::new(&c.market_data_transport)
                    .and_then(|client| work(&client, &c))
                    .map_err(|error| failure_code(error.as_ref()));
                if tx.send(result).is_ok() {
                    notify.signal(ControllerEvent::Preparation);
                }
            })?;
        Ok(Self(rx))
    }

    fn take(pending: &mut Option<Self>) -> Option<std::result::Result<T, String>> {
        let result = match pending.as_ref()?.0.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err("instrument_preparation_exited".into()),
        };
        *pending = None;
        Some(result)
    }
}

/// One archive coverage read: the daily bars that qualify readiness and the
/// mean traded value the scanner ranks with. It runs on its own thread because
/// the archive connects with a timeout longer than an executable quote's two
/// second window; the controller thread never waits on it.
pub(in crate::runtime::wide) struct Sweep(Receiver<std::result::Result<Covered, String>>);

/// A finished coverage read. A recovery recheck also refreshes the dashboard
/// status; a volume load only feeds the scanner's ranking.
struct Covered {
    recovery: bool,
    report: preparation::CoverageReport,
}

impl Sweep {
    fn spawn(
        request: preparation::PreparationRequest,
        recovery: bool,
        notify: Notify,
    ) -> Result<Self> {
        let (tx, rx) = sync_channel(1);
        thread::Builder::new()
            .name("archive-coverage".into())
            .spawn(move || {
                let report = preparation::coverage_report(
                    &request.config,
                    &request.instruments,
                    &request.required_sessions,
                    request.target_session,
                    request.previous_session,
                );
                if tx.send(Ok(Covered { recovery, report })).is_ok() {
                    notify.signal(ControllerEvent::Preparation);
                }
            })?;
        Ok(Self(rx))
    }

    fn take(pending: &mut Option<Self>) -> Option<std::result::Result<Covered, String>> {
        let result = match pending.as_ref()?.0.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err("archive_coverage_exited".into()),
        };
        *pending = None;
        Some(result)
    }
}

/// One nightly/pre-open `cash_swing` rebalance plan replay from the TimescaleDB
/// daily bar archive. Runs on a background thread so Postgres I/O never blocks
/// the trading controller.
pub(in crate::runtime::wide) struct SwingPlanJob(
    Receiver<std::result::Result<nivra_core::book::SwingRebalancePlan, String>>,
);

enum SwingPlanTarget {
    Accepted(Box<crate::runtime::strategy_library::SwingEntry>),
    Fallback(crate::runtime::strategy_library::reference::ReferenceSwing),
}

impl SwingPlanJob {
    fn spawn(
        c: Config,
        target: SwingPlanTarget,
        plan_date: NaiveDate,
        basis_date: NaiveDate,
        live_holdings: BTreeMap<String, u64>,
        notify: Notify,
    ) -> Result<Self> {
        let (tx, rx) = sync_channel(1);
        thread::Builder::new()
            .name("swing-plan".into())
            .spawn(move || {
                let result = match &target {
                    SwingPlanTarget::Accepted(entry) => {
                        crate::runtime::swing::generate_plan_from_archive(
                            &c,
                            entry,
                            plan_date,
                            basis_date,
                            &live_holdings,
                        )
                    }
                    SwingPlanTarget::Fallback(reference) => {
                        crate::runtime::swing::generate_fallback_plan_from_archive(
                            &c,
                            reference,
                            plan_date,
                            basis_date,
                            &live_holdings,
                        )
                    }
                }
                .map_err(|error| failure_code(error.as_ref()));
                if tx.send(result).is_ok() {
                    notify.signal(ControllerEvent::Preparation);
                }
            })?;
        Ok(Self(rx))
    }

    fn take(
        pending: &mut Option<Self>,
    ) -> Option<std::result::Result<nivra_core::book::SwingRebalancePlan, String>> {
        let result = match pending.as_ref()?.0.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err("swing_plan_worker_exited".into()),
        };
        *pending = None;
        Some(result)
    }
}

impl Controller {
    /// A service stop waits briefly for the cancelled preparation so its attempt
    /// is recorded failed, and retryable in the window, instead of left
    /// interrupted for review. A worker that does not finish stays interrupted.
    pub(super) fn settle_cancelled_history(
        &mut self,
        mut worker: preparation::PreparationWorker,
    ) -> serde_json::Value {
        let deadline = std::time::Instant::now() + HISTORY_CANCEL_WAIT;
        loop {
            if let Some(report) = worker.poll() {
                let recorded = serde_json::to_value(report).is_ok_and(|report| {
                    self.history_attempt
                        .completed(&self.config, millis(), &report)
                        .is_ok()
                });
                return serde_json::json!({"cancelled":true,"attempt_completed":recorded});
            }
            if std::time::Instant::now() >= deadline {
                return serde_json::json!({"cancelled":true,"attempt_completed":false});
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    pub(super) fn prepare_universe(&mut self, t: Now) -> Result<()> {
        let Now { now, day, .. } = t;
        let c = &self.config;
        if let Some(result) = Preparation::take(&mut self.pending_universe) {
            self.retry = millis() + c.universe_prepare_retry_ms as i64;
            match result {
                Ok(prepared) => {
                    let mut tradable = prepared.instruments.clone();
                    tradable.extend(self.option_instruments.iter().cloned());
                    self.tradable = Arc::new(tradable);
                    self.tradable_by_key = instrument_index(&self.tradable);
                    if let Ok(mut catalog) = self.instrument_catalog.lock() {
                        *catalog = Some(super::super::super::instrument_display::Catalog::new(
                            prepared.dashboard_projection(),
                        ));
                    }
                    super::super::super::instrument_display::start(
                        c,
                        &self.instrument_catalog,
                        &self.display_catalog_started,
                    );
                    self.universe = Some(Arc::new(prepared));
                    self.volume_history_loaded = false;
                }
                Err(reason) => eprintln!("universe_prepare_failed reason={reason}"),
            }
        }
        if self.universe.is_none()
            && self.pending_universe.is_none()
            && day <= c.session
            && c.is_trading_day(day)?
            && now >= self.retry
        {
            self.pending_universe = Some(Preparation::spawn(
                c,
                self.events.notify(),
                universe::prepare,
            )?);
        }
        Ok(())
    }

    pub(super) fn prepare_options(&mut self, t: Now) -> Result<()> {
        let Now { now, day, .. } = t;
        let c = &self.config;
        let session_date = nivra_core::time::ExchangeDate::parse(&c.session.to_string())?;
        // Run the expired-position resume guard independently of catalog
        // preparation so an unsettled expired contract always halts the book.
        if c.nifty_options.enabled
            && !self.p.halted
            && let Err(reason) = options::expiry::resume_guard(&self.p, session_date)
        {
            self.p.halted = true;
            self.p.health = reason.to_string();
            persist(
                &mut self.db,
                c,
                &self.p,
                millis(),
                None,
                None,
                "option_expiry_guard",
            )?;
        }
        if let Some(result) = Preparation::take(&mut self.pending_options) {
            match result {
                Ok(prepared) if prepared.session != session_date => {
                    // Discard stale async preparation from a prior session.
                }
                Ok(prepared) => {
                    let catalog = prepared.catalog()?;
                    let instruments = prepared.instruments()?;
                    if let Some(writer) = &self.archive {
                        use nivra_store::market_archive::options::{
                            ContractMaster, OptionEvidence, OptionSpot,
                        };
                        writer.options.offer(
                            c.session,
                            prepared.received_ms,
                            OptionEvidence::Master(ContractMaster {
                                contracts: prepared.contracts.clone(),
                                spot: OptionSpot {
                                    key: prepared.underlying_key.clone(),
                                    price: prepared.spot,
                                    source_ms: prepared.spot_source_at,
                                    receipt_ms: prepared.spot_received_at,
                                },
                                contract_sha256: prepared.contract_sha256.clone(),
                                bod_sha256: prepared.bod_sha256.clone(),
                            }),
                        );
                    }
                    self.p.options = Some(catalog);
                    self.p.fee_schedule = Some(c.fee_schedule()?);
                    // Replace the option slice atomically instead of appending
                    // so rolled or recentered catalogs never leak stale keys.
                    let mut tradable = self
                        .universe
                        .as_ref()
                        .map(|u| u.instruments.clone())
                        .unwrap_or_default();
                    tradable.extend(instruments.iter().cloned());
                    self.tradable = Arc::new(tradable);
                    self.tradable_by_key = instrument_index(&self.tradable);
                    self.option_instruments = instruments;
                    self.option_status = prepared.dashboard_projection();
                    self.option_universe = Some(prepared);
                }
                Err(reason) => {
                    if let Some(writer) = &self.archive {
                        writer.options.offer(
                            c.session,
                            now,
                            crate::runtime::market_archive::options::gap(&reason),
                        );
                    }
                    if self.option_universe.is_none() {
                        self.option_status =
                            serde_json::json!({"status":"unavailable","reason":reason});
                    }
                }
            }
        }
        // Held-to-flat expiry-day rollover: if we kept today's expiry only to
        // manage an expiring lot and that lot has now closed, drop the expiring
        // catalog so we immediately rebuild onto the nearest future expiry.
        if let Some(loaded) = &self.option_universe
            && loaded.expiry == session_date
        {
            let still_holds_expiring = self.p.positions.keys().any(|key| {
                options::is_option_key(key)
                    && self
                        .p
                        .option_contract(key)
                        .is_some_and(|contract| contract.expiry == session_date)
            });
            if !still_holds_expiring {
                self.option_universe = None;
                self.option_retry = 0;
            }
        }
        let fresh_spot = options::spot_quote(&self.index_context, c, now);
        let needs_recenter = self
            .option_universe
            .as_ref()
            .zip(fresh_spot.as_ref())
            .is_some_and(|(loaded, spot)| needs_strike_recenter(loaded, spot.price));
        if c.nifty_options.enabled
            && (self.option_universe.is_none() || needs_recenter)
            && self.pending_options.is_none()
            && self.universe.is_some()
            && day == c.session
            && now >= self.option_retry
        {
            self.option_retry = millis() + 15_000;
            if let Some(spot) = fresh_spot {
                let held = options::universe::HeldContracts::of(&self.p);
                self.pending_options = Some(Preparation::spawn(
                    c,
                    self.events.notify(),
                    move |client, c| options::prepare(client, c, spot, now, &held),
                )?);
            } else if self.option_universe.is_none() {
                self.option_status = serde_json::json!({
                    "status":"waiting_for_spot",
                    "reason":"option_spot_unavailable",
                });
            }
        }
        Ok(())
    }

    pub(in crate::runtime::wide) fn prepare_history(&mut self, t: Now) -> Result<()> {
        let Now { now, day, m } = t;
        // A finished archive read touches only in-memory state and is applied
        // before this pass plans the next one.
        if let Some(finished) = Sweep::take(&mut self.pending_coverage) {
            self.apply_coverage(now, finished)?;
        }
        let c = &self.config;
        if let Some(worker) = self.history_worker.as_mut() {
            if now >= worker.deadline_ms() || day != c.session {
                worker.cancel();
            }
            if let Some(report) = worker.poll() {
                self.history_status = serde_json::to_value(report)?;
                self.history_attempt
                    .completed(c, now, &self.history_status)?;
                self.history_status["universe_session"] =
                    self.history_status["target_session"].clone();
                self.history_worker = None;
                self.volume_history_loaded = false;
            }
        }
        let window = if history_attempt_window(c, day, m) && self.history_attempt.due(c, now) {
            Some(preparation::PreparationWindow::PreOpen)
        } else if late_preparation_due(c, day, m, now, &self.history_attempt) {
            Some(preparation::PreparationWindow::LateStart)
        } else {
            None
        };
        if c.history_preparation_enabled
            && let Some(window) = window
            && self.history_worker.is_none()
            && let Some(u) = &self.universe
        {
            self.history_attempt.started(c, now)?;
            let request = preparation_request(c, &u.instruments, now, window);
            match request.and_then(preparation::PreparationWorker::spawn) {
                Ok(worker) => {
                    self.history_worker = Some(worker);
                    self.history_status =
                        serde_json::json!({"status":"PENDING","target_session":day});
                }
                Err(error) => {
                    self.history_status = serde_json::json!({"status":"BLOCKED","target_session":day,"reason":"history_preparation_admission_failed","failure":failure_code(error.as_ref())});
                    self.history_attempt
                        .completed(c, now, &self.history_status)?;
                }
            }
        }
        // Restart after the acquisition cutoff must revalidate original receipts.
        // Never restart downloads or infer readiness from a stale projection.
        // The read connects to the archive with a three second timeout, longer
        // than the two second executable-quote window, so it runs on its own
        // thread and the loop keeps evaluating protective exits.
        let recovery = c.history_preparation_enabled
            && day == c.session
            && (c.history_preparation_cutoff_minute..c.execution.session_end_minute).contains(&m)
            && self.history_worker.is_none()
            && (self.last_history_check == 0
                || now - self.last_history_check >= c.history_preparation_check_interval_ms);
        if (recovery || !self.volume_history_loaded)
            && self.pending_coverage.is_none()
            && now >= self.coverage_retry_at
            && let Some(u) = self.universe.as_ref()
        {
            match preparation_request(
                c,
                &u.instruments,
                now,
                preparation::PreparationWindow::PreOpen,
            )
            .and_then(|request| Sweep::spawn(request, recovery, self.events.notify()))
            {
                Ok(sweep) => {
                    self.pending_coverage = Some(sweep);
                    if recovery {
                        self.last_history_check = now;
                    }
                }
                Err(error) => {
                    // No calendar window or archive configuration: record it and
                    // try again later instead of reading on the controller thread.
                    let code = failure_code(error.as_ref());
                    eprintln!("archive_coverage_unavailable reason={code}");
                    self.coverage_retry_at = now.saturating_add(COVERAGE_RETRY_MS);
                    if recovery {
                        self.history_status = serde_json::json!({
                            "status":"UNKNOWN",
                            "target_session":c.session,
                            "reason":code,
                        });
                        self.last_history_check = now;
                    }
                }
            }
        }
        self.history_status["last_attempt"] = self.history_attempt.last_report();
        self.history_status["attempts"] = serde_json::json!(self.history_attempt.count);
        Ok(())
    }

    /// Apply a finished coverage read on the controller thread. It touches only
    /// in-memory state and the JSON the dashboard reads.
    fn apply_coverage(
        &mut self,
        now: i64,
        finished: std::result::Result<Covered, String>,
    ) -> Result<()> {
        let Covered { recovery, report } = match finished {
            Ok(report) => report,
            Err(code) => {
                // The worker exited or would not start. Nothing was read, so the
                // session keeps the status it had and the next read waits.
                eprintln!("archive_coverage_unavailable reason={code}");
                self.coverage_retry_at = now.saturating_add(COVERAGE_RETRY_MS);
                return Ok(());
            }
        };
        let minimum = self.config.history_avg_daily_volume_min_sessions.max(1);
        for (key, (average, sessions)) in &report.daily_volumes {
            if *sessions >= minimum {
                let sample = self.scan.samples.entry(key.clone()).or_default();
                sample.avg_daily_volume = Some(*average);
                sample.avg_daily_volume_sessions = Some(*sessions);
            }
        }
        self.volume_history_loaded = true;
        if recovery {
            self.history_status =
                serde_json::to_value(&report).map_err(|_| "archive_coverage_serialize")?;
            self.history_status["universe_session"] = self.history_status["target_session"].clone();
        }
        Ok(())
    }

    pub(super) fn check_readiness(&mut self, t: Now) {
        let Now { now, day, m } = t;
        let c = &self.config;
        if now.saturating_sub(self.last_readiness) >= c.model_readiness_check_interval_ms
            || self.last_readiness == 0
        {
            self.readiness_status = readiness_snapshot(c, &self.p, now, &self.history_status);
            if day == c.session
                && (c.history_preparation_start_minute..c.execution.session_start_minute)
                    .contains(&m)
                && self.readiness_status["status"] != "ready"
            {
                self.alerts.emit(
                    Event::ReadinessBlocked,
                    c.session,
                    serde_json::json!({"ready":false}),
                );
            }
            self.last_readiness = now;
        }
    }

    pub(super) fn session_active(&self, t: Now) -> Result<bool> {
        let Now { now, day, m } = t;
        let c = &self.config;
        let active = c
            .calendar_at(day)?
            .is_open(nivra_core::time::Timestamp::from_epoch_millis(now)?)?
            && day == c.session
            && (c.execution.session_start_minute..c.execution.session_end_minute).contains(&m)
            && !self.p.closed
            && !self.p.stopped;
        Ok(active)
    }

    pub(super) fn track_feed_activity(&mut self, now: i64, active: bool) {
        let c = &self.config;
        if !active || self.p.halted {
            note_feed_health(&self.feature_store, now, false);
            self.feed_worker = None;
            self.feed_fallback_seen = false;
            self.feed_full_live = false;
            self.feed_carried.clear();
            self.feed_chain_silent.clear();
            self.derivatives_context = None;
            self.feed_health =
                serde_json::json!({"mode":"rest","state":"inactive","fallback":false});
        }
        if active && !self.session_started {
            self.alerts.emit(
                Event::SessionStart,
                c.session,
                serde_json::json!({"resumed":!self.p.fills.is_empty()}),
            );
            self.session_started = true;
        }
    }

    pub(super) fn history_admitted(&self) -> bool {
        history_admitted(&self.config, &self.history_status)
    }

    /// Generate and store the `cash_swing` opening rebalance plan for `c.session`
    /// once the active `archive_bars_luau_v1` swing strategy is resolved and
    /// official daily bars through the prior trading session exist in the archive.
    /// With no version to run, store the protective plan that sells every held
    /// swing lot at the open instead.
    pub(super) fn prepare_swing_plan(&mut self, t: Now) -> Result<()> {
        let Now { now, day, m } = t;
        if let Some(result) = SwingPlanJob::take(&mut self.pending_swing_plan) {
            self.swing_plan_retry_at = now + 60_000;
            match result {
                Ok(plan) => match crate::runtime::swing::store_plan(&mut self.db, &plan, now) {
                    Ok(_) => {
                        if self.swing_plan_done_for == Some(plan.plan_date) {
                            self.swing_plan_done_for = None;
                        }
                        if plan.plan_date == self.config.session {
                            self.pending_swing_keys =
                                crate::runtime::swing::pending_order_keys(&self.db, plan.plan_date)
                                    .unwrap_or_default()
                                    .into_iter()
                                    .collect();
                        }
                    }
                    Err(error) => {
                        eprintln!(
                            "swing_plan_store_failed reason={}",
                            failure_code(error.as_ref())
                        );
                    }
                },
                Err(reason) => {
                    eprintln!("swing_plan_generate_failed reason={reason}");
                }
            }
        }
        let c = &self.config;
        if self.pending_swing_plan.is_some()
            || now < self.swing_plan_retry_at
            || day != c.session
            || m >= c.sleeves.cash_swing.open_until_minute
            || self.p.closed
            || self.p.stopped
        {
            return Ok(());
        }
        if crate::runtime::swing::stored_plan(&self.db, c.session)?.is_some() {
            return Ok(());
        }
        let Some(cfg) = self.event_config.as_ref() else {
            return Ok(());
        };
        // The pre-open mailbox closes at the open. Only then freeze today's plan.
        if m < c.execution.session_start_minute
            && cfg
                .agent
                .as_ref()
                .is_some_and(|agent| agent.lanes.contains_key(&crate::runtime::agent::Lane::Desk))
        {
            return Ok(());
        }
        let Ok(policy) = cfg.sleeve_policy(SleeveId::CashSwing) else {
            return Ok(());
        };
        let Ok(root) = crate::runtime::strategy_library::root(c) else {
            return Ok(());
        };
        let library = crate::runtime::strategy_library::Library::at(root);
        let Ok(resolved) = crate::runtime::strategy_library::choice::choose(&library, &policy)
        else {
            return Ok(());
        };
        let Ok(calendar) = c.calendar_at(c.session) else {
            return Ok(());
        };
        let mut cursor = c.session;
        let mut basis_date = None;
        for _ in 0..15 {
            let Some(prev) = cursor.pred_opt() else {
                break;
            };
            cursor = prev;
            let Ok(ex_date) = nivra_core::time::ExchangeDate::from_date(prev) else {
                break;
            };
            if calendar.hours(ex_date).ok().flatten().is_some() {
                basis_date = Some(prev);
                break;
            }
        }
        let Some(basis_date) = basis_date else {
            return Ok(());
        };
        let refused = resolved.refused();
        let target = match resolved.running {
            Some(crate::runtime::strategy_library::choice::Running::SwingAccepted(entry)) => {
                SwingPlanTarget::Accepted(entry)
            }
            Some(crate::runtime::strategy_library::choice::Running::SwingFallback(reference)) => {
                SwingPlanTarget::Fallback(reference)
            }
            _ => {
                // Told to run no version (demoted, refused or stood down): every
                // held lot still gets its exit at the open. With no choice made
                // yet, the lots wait for one.
                if !refused {
                    return Ok(());
                }
                let stored = crate::runtime::swing::protective_plan(&self.p, c.session, basis_date)
                    .and_then(|plan| match plan {
                        Some(plan) => crate::runtime::swing::store_plan(&mut self.db, &plan, now),
                        None => Ok(false),
                    });
                if let Err(error) = stored {
                    self.swing_plan_retry_at = now + 60_000;
                    eprintln!(
                        "swing_protective_plan_failed reason={}",
                        failure_code(error.as_ref())
                    );
                }
                return Ok(());
            }
        };
        if c.market_archive.is_none() {
            return Ok(());
        }
        let live_holdings: BTreeMap<String, u64> = self
            .p
            .positions
            .iter()
            .filter(|(_, pos)| pos.sleeve == SleeveId::CashSwing && pos.units > 0)
            .map(|(k, pos)| (k.clone(), pos.units))
            .collect();
        self.pending_swing_plan = Some(SwingPlanJob::spawn(
            Config::clone(c),
            target,
            c.session,
            basis_date,
            live_holdings,
            self.events.notify(),
        )?);
        Ok(())
    }
}
