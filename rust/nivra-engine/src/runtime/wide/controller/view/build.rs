//! The dashboard view, built off the controller thread.
//!
//! A pass that publishes captures a [`Snapshot`]: a copy of the portfolio,
//! the controller's own small status values and shared handles. The summary
//! publisher thread builds the JSON tree from it with [`ViewBuilder`], which
//! keeps its own read-only connection to the book and does every file read,
//! so a long book or a slow disk never delays a trading pass.
use super::super::option_inputs::{OptionsRun, option_slots, options_authority};
use super::super::strategy_run::RunStatus;
use super::*;
use crate::runtime::harness::ResearchSettings;
use crate::runtime::strategy_library::choice::ChoicePolicy;
use nivra_core::finance::Amount;

/// Everything one published view reads, captured on the controller thread.
pub(in crate::runtime::wide::controller) struct Snapshot {
    /// The pass clock the equity checkpoint is recorded at.
    pub(super) sampled_at_ms: i64,
    /// The completion sample that owns `as_of_ms`, the heartbeat and the
    /// research projections.
    pub(super) completed_at_ms: i64,
    pub(super) day: NaiveDate,
    pub(super) interval_ms: u64,
    pub(super) loop_generation: u64,
    pub(super) config: Arc<Config>,
    pub(super) p: Portfolio,
    pub(super) equity: Option<Amount>,
    pub(super) equity_series: Arc<Mutex<web::EquitySeries>>,
    pub(super) status: String,
    pub(super) session_active: bool,
    pub(super) entry_status: &'static str,
    pub(super) history_admitted: bool,
    pub(super) research_context_unavailable: bool,
    /// The planner's parts the view reads, when the book has a planner.
    pub(super) planner: Option<Planner>,
    pub(super) universe: Option<Arc<Universe>>,
    pub(super) discovery: Option<Discovery>,
    /// The ten best scanner rows.
    pub(super) ranking: Vec<(Amount, String, i64)>,
    pub(super) statuses: Statuses,
    pub(super) cash_run: Option<RunStatus>,
    pub(super) options_run: OptionsRun,
    pub(super) latency: latency::LatencyTotals,
    pub(super) feature_store: Arc<Mutex<FeatureStore>>,
    pub(super) instrument_catalog: Arc<Mutex<Option<crate::runtime::instrument_display::Catalog>>>,
}

pub(in crate::runtime::wide::controller) struct Planner {
    pub(super) research_tools: Option<ResearchSettings>,
    pub(super) options_policy: Option<ChoicePolicy>,
}

/// Scanner inputs copied off the controller thread when no recent rank is cached.
pub(in crate::runtime::wide::controller) struct ProjectDiscovery {
    pub(super) scan: Scanner,
    pub(super) settings: crate::runtime::discovery::Settings,
    pub(super) now: i64,
}

/// The scanner projection the view shows.
pub(in crate::runtime::wide::controller) enum Discovery {
    /// The last rank's projection, shared with the controller.
    Ranked(Arc<serde_json::Value>),
    /// No recent rank: project this scanner copy here, so ages never freeze.
    Project(Box<ProjectDiscovery>),
}

/// The controller's own status values, copied as they stand.
pub(in crate::runtime::wide::controller) struct Statuses {
    pub(super) feed: serde_json::Value,
    pub(super) options: serde_json::Value,
    pub(super) research_tasks: serde_json::Value,
    pub(super) retention: serde_json::Value,
    pub(super) readiness: serde_json::Value,
    pub(super) history: serde_json::Value,
    pub(super) archive: serde_json::Value,
    pub(super) scan_telemetry: serde_json::Value,
    pub(super) index_feeds: Option<serde_json::Value>,
    pub(super) read_failure: Option<String>,
    pub(super) read_failures: BTreeMap<&'static str, String>,
    /// The pi lanes' status and research loop.
    pub(super) agent: Option<(serde_json::Value, serde_json::Value)>,
}

/// What the view builder keeps between views: cached file reads, the
/// instrument display status and a read-only connection to the book, all
/// for one session directory.
pub(in crate::runtime::wide::controller) struct ViewBuilder {
    directory: PathBuf,
    book: Option<Connection>,
    equity: Option<Connection>,
    /// The session's fixed daily basis, from the last recorded sample.
    day: equity::DayBasis,
    reads: ViewReads,
    display: serde_json::Value,
    /// The last failure printed, so a failure repeated every view is printed
    /// once.
    failure: Option<String>,
}

impl Default for ViewBuilder {
    fn default() -> Self {
        Self {
            directory: PathBuf::new(),
            book: None,
            equity: None,
            day: equity::DayBasis::default(),
            reads: ViewReads::default(),
            display: serde_json::json!({"status":"not_prepared"}),
            failure: None,
        }
    }
}

impl ViewBuilder {
    /// The view for `s`, or `None` when a part of it fails. The failure is
    /// printed once and the dashboard keeps the last view; the paper loop
    /// never waits on it.
    pub(super) fn view(&mut self, s: Snapshot) -> Option<serde_json::Value> {
        if self.directory != s.config.directory {
            *self = Self {
                directory: s.config.directory.clone(),
                ..Self::default()
            };
        }
        if let Err(error) = self.sample_equity(&s) {
            eprintln!("{error}");
        }
        match equity::day_transfers(&s.p, s.config.session) {
            Ok(transfers) => self.day.transfers = transfers,
            Err(error) => eprintln!("sleeve_day_transfers_failed reason={error}"),
        }
        match self.build(s) {
            Ok(mut view) => {
                equity::annotate_day(&mut view, &self.day);
                if let Some(db) = &self.equity
                    && let Err(error) = equity::record_slots(db, &mut view)
                {
                    eprintln!("slot_history_failed reason={error}");
                }
                self.failure = None;
                Some(view)
            }
            Err(error) => {
                let code = failure_code(error.as_ref());
                if self.failure.as_deref() != Some(code.as_str()) {
                    eprintln!("dashboard_view_failed reason={code}");
                    self.failure = Some(code);
                }
                None
            }
        }
    }

    /// The book, opened read-only once per session directory. Readers never
    /// block the controller's writes in WAL mode.
    fn book(&mut self) -> Result<&Connection> {
        if self.book.is_none() {
            let db =
                crate::runtime::open_book_current_read_only(&self.directory.join("paper.sqlite"))?;
            // This thread may wait for a checkpoint; the controller never does.
            db.busy_timeout(Duration::from_millis(250))?;
            self.book = Some(db);
        }
        self.book
            .as_ref()
            .ok_or_else(|| "dashboard_book_unavailable".into())
    }

    /// Add the pass's equity to the dashboard series and the session's
    /// checkpoint store, once per sample interval.
    fn sample_equity(&mut self, s: &Snapshot) -> Result<()> {
        let Some(equity) = s.equity else {
            return Ok(());
        };
        if self.equity.is_none() {
            let db = equity::open(&self.directory)?;
            db.execute_batch(equity::DAY_SCHEMA)?;
            self.day.opening = equity::stored_opening(&db, s.config.session)?;
            self.equity = Some(db);
        }
        let db = self
            .equity
            .as_ref()
            .ok_or("equity_checkpoint_open_failed")?;
        let mut series = s
            .equity_series
            .lock()
            .map_err(|_| Fail::new("equity_series_lock"))?;
        if !series.accepts(s.sampled_at_ms) {
            return Ok(());
        }
        // A sleeve that cannot be valued drops the breakdown, never the account point.
        let sleeves = equity::sleeves(&s.p, s.sampled_at_ms)
            .inspect_err(|error| eprintln!("equity_checkpoint_sleeves_failed reason={error}"))
            .ok();
        // A failed daily row costs the sleeve history one sample, never the account point.
        if let Some(marks) = sleeves.as_ref() {
            match equity::record_day(db, s.config.session, &s.p, marks) {
                Ok(day) => self.day = day,
                Err(error) => eprintln!(
                    "sleeve_day_write_failed reason={}",
                    failure_code(error.as_ref())
                ),
            }
        }
        equity::sample(
            db,
            s.config.session,
            &mut series,
            web::EquityCheckpoint {
                at: s.sampled_at_ms,
                sleeves: sleeves.as_ref(),
                cash: &s.p.cash.to_string(),
                equity: &equity.to_string(),
                // The valuation is only as fresh as its oldest mark.
                stale_marks: Some(s.p.stale_marks(s.sampled_at_ms).len()),
            },
        )?;
        Ok(())
    }

    fn build(&mut self, s: Snapshot) -> Result<serde_json::Value> {
        let Snapshot {
            sampled_at_ms: _,
            equity_series: _,
            completed_at_ms,
            day,
            interval_ms,
            loop_generation,
            config: c,
            p,
            equity,
            status,
            session_active,
            entry_status,
            history_admitted,
            research_context_unavailable,
            planner,
            universe,
            discovery,
            ranking,
            statuses,
            cash_run,
            options_run,
            latency,
            feature_store,
            instrument_catalog,
        } = s;
        if let Some(display) = crate::runtime::instrument_display::status(&instrument_catalog) {
            self.display = display;
        }
        let discovery = discovery.map(|discovery| {
            let mut status = match discovery {
                Discovery::Ranked(projection) => projection.as_ref().clone(),
                Discovery::Project(project) => crate::runtime::discovery::project(
                    &project.scan,
                    universe.as_ref().map_or(&[][..], |u| &u.instruments),
                    &project.settings,
                    project.now,
                ),
            };
            if let serde_json::Value::Object(health) = &mut status
                && let Some(telemetry) = statuses.scan_telemetry.as_object()
            {
                health.extend(telemetry.clone());
            }
            if let Ok(store) = feature_store.lock() {
                status["feature_store"] = store.status();
            }
            status
        });
        let research_library = planner
            .as_ref()
            .map(|planner| self.research_library(&c, planner.research_tools.as_ref()));
        let mut planner_status = serde_json::json!({"status":"disabled_no_plan"});
        planner_status["nifty_options"] = statuses.options.clone();
        planner_status["authority"] = serde_json::json!("pi");
        planner_status["calls_used"] = serde_json::to_value(self.reads.spend.read(&c))?;
        let oldest = discovery
            .as_ref()
            .and_then(|d| d["oldest_fresh_age_ms"].as_i64());
        let reasons = discovery
            .as_ref()
            .map(|d| d["screen_reasons"].clone())
            .unwrap_or_else(|| serde_json::json!({}));
        let scanned_count = discovery
            .as_ref()
            .and_then(|d| d["fresh_count"].as_u64())
            .unwrap_or(0);
        let initialization = serde_json::json!({"stage":if p.halted {"halted_requires_review"} else if !history_admitted {"waiting_for_history"} else {entry_status},"paper_only":true});
        let owner_activity = planner
            .as_ref()
            .and_then(|_| crate::runtime::decision::activity_analytics(&c, &p).ok());
        let operational_health = self.operational_health(&c, day, completed_at_ms)?;
        let display = self.display.clone();
        let db = self.book()?;
        let slots = option_slots(&c, planner.as_ref().and_then(|p| p.options_policy.as_ref()));
        let mut strategy_execution = match cash_run {
            Some(run) => run.json(db, &p),
            None => serde_json::json!({"enabled":false}),
        };
        strategy_execution["options"] = options_run.json(db, &p, slots.clone());
        let risk = risk_status(&p, completed_at_ms)?;
        let sleeves = sleeves::rows(
            db,
            &p,
            completed_at_ms,
            c.session,
            &strategy_execution,
            &risk,
            entry_status,
        )?;
        let swing_plan = crate::runtime::swing::summary(db, c.session)
            .unwrap_or_else(|_| serde_json::json!({"plan_date": c.session, "present": false}));
        let mut v_json = serde_json::json!({"research_library":research_library,"instrument_display":display,"paper_only":true,"live_enabled":LIVE_ENABLED,"account":c.account,"authorized_session":c.session,"next_session_config":c.next_sessions(day)?,"policy":p.policy,"model_led":p.model_led,"strategy_decision":rollover::published_decision(&c),"status":status,"session_active":session_active,"as_of_ms":completed_at_ms,"universe_size":universe.as_ref().map(|u|u.instruments.len()),"universe_exclusions":universe.as_ref().map(|u|&u.exclusions),"security_ready":universe.is_some(),"scanned_count":scanned_count,"pending_count":universe.as_ref().map(|u|u.instruments.len().saturating_sub(scanned_count as usize)),"market_feed":statuses.feed,"oldest_scan_age_ms":oldest,"screen_reasons":reasons,"discovery":discovery,"ranking":ranking,"capital":p.allocation()?,"sleeves":sleeves,"planner":planner_status,"nifty_options":statuses.options,"research_tasks":statuses.research_tasks,"activity_attribution":owner_activity,"retention":statuses.retention,"readiness":statuses.readiness,"history_preparation":statuses.history,"model_initialization":initialization,"model_status":"model-led","entry_status":entry_status,"realised_net_pnl_by_fill":p.realised_net_pnl(),"portfolio":p,"read_failure_reason":statuses.read_failure,"read_failures":statuses.read_failures,"market_archive":statuses.archive,"fee_policy":format!("SIMULATION_ONLY: {}", serde_json::to_string(&p.costs.clone().ok_or("paper_costs_required")?)?),"updater":crate::updater_status::dashboard_status()});
        if let Some((agent, research_loop)) = statuses.agent {
            v_json["agent"] = agent;
            v_json["research_loop"] = research_loop;
        }
        v_json["strategy_execution"] = strategy_execution;
        v_json["qualification_policy"] =
            serde_json::json!(c.planner.as_ref().map(|p| p.qualification_policy()));
        v_json["options_authority"] = options_authority(&p, slots);
        v_json["chart_indices"] = serde_json::json!({"nifty":c.nifty_options.underlying_key,"indices":c.index_feeds.keys});
        v_json["swing_plan"] = swing_plan;
        v_json["risk"] = risk;
        v_json["position_origins"] = serde_json::json!(
            p.positions
                .iter()
                .filter_map(|(key, position)| {
                    nivra_core::decision::position_origin(&p, position).map(|origin| (key, origin))
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        );
        // The summary reads these instead of parsing the portfolio again.
        v_json["portfolio_equity"] = serde_json::json!(equity.map(|equity| equity.to_string()));
        v_json["portfolio_stale_marks"] = serde_json::to_value(p.stale_marks(completed_at_ms))?;
        v_json["research_context"] = research_context_status(research_context_unavailable);
        v_json["controller_heartbeat"] = crate::runtime::operational_health::heartbeat(
            completed_at_ms,
            interval_ms,
            loop_generation,
        );
        v_json["operational_health"] = operational_health;
        let db_size_bytes = fs::metadata(c.directory.join("paper.sqlite"))
            .ok()
            .map(|meta| meta.len());
        v_json["controller_latency"] = latency.view(db_size_bytes);
        if let Some(index_feeds) = statuses.index_feeds {
            // Additive, non-tradeable index context; cash fields stay unchanged.
            v_json["index_feeds"] = index_feeds;
        }
        Ok(v_json)
    }

    fn research_library(
        &mut self,
        c: &Config,
        settings: Option<&ResearchSettings>,
    ) -> serde_json::Value {
        let ledger = crate::runtime::experiment_ledger::file_path(&c.directory);
        let key = serde_json::to_string(&settings)
            .ok()
            .zip(FileStamp::sqlite(&ledger));
        self.reads.research_library.get(key, || {
            crate::runtime::experiment_ledger::research::library(c, settings)
                .unwrap_or_else(|_| serde_json::json!({"status":"unavailable","reason":"original_research_library_unavailable","items":[],"activation_authorized":false}))
        })
    }

    fn operational_health(
        &mut self,
        c: &Config,
        day: NaiveDate,
        completed_at_ms: i64,
    ) -> Result<serde_json::Value> {
        let operational_health = crate::runtime::operational_health::capture(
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
