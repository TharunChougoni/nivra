//! What the options strategy is called on: the near-the-money chain and spot.
use super::super::strategy_run::Frozen;
use super::*;
use crate::runtime::options::{
    chain,
    strategy_view::{OptionView, STRIKES_NEAR},
};
use crate::runtime::strategy_library::choice::ChoicePolicy;
use nivra_core::book::{OptionsAuthority, SessionSlot, SleeveId};
use serde_json::{Value, json};

/// The options executor for a policy that names an options reference, on a
/// book with the option mandate. The sleeve has no entry writer otherwise.
pub(super) fn runner(
    c: &Config,
    cfg: Option<&planner::PlannerConfig>,
    initial_authority: Option<OptionsAuthority>,
    notify: Notify,
) -> Result<Option<super::super::strategy_run::StrategyRun>> {
    let Some(cfg) = cfg.filter(|cfg| cfg.runs_options(c)) else {
        return Ok(None);
    };
    let slot = match initial_authority {
        Some(OptionsAuthority::Active { slot, .. }) => Some(slot),
        _ => None,
    };
    Ok(Some(super::super::strategy_run::StrategyRun::new(
        crate::runtime::strategy_library::Library::at(crate::runtime::strategy_library::root(c)?),
        cfg.effective_strategy_worker(),
        cfg.sleeve_policy(SleeveId::Options)?.with_slot(slot),
        Some(notify),
    )))
}

/// The contracts whose pushed depth calls the options strategy.
pub(super) fn strategy_keys(
    p: &Portfolio,
    index: &super::super::IndexContext,
    c: &Config,
) -> Vec<String> {
    p.options
        .as_ref()
        .zip(index.point(&c.nifty_options.underlying_key))
        .and_then(|(catalog, (spot, ..))| chain::near_keys(catalog, spot, STRIKES_NEAR).ok())
        .unwrap_or_default()
}

impl Controller {
    /// Take the newest index tick from the feed. The index context follows the
    /// slower ranking cadence, which would leave spot past the executable bound.
    fn refresh_spot(&mut self) -> Result<()> {
        let key = &self.config.nifty_options.underlying_key;
        let Some(worker) = self.feed_worker.as_ref().filter(|_| {
            self.config.index_feeds.enabled && self.config.index_feeds.keys.contains(key)
        }) else {
            return Ok(());
        };
        if let Some(point) = worker.price(key)? {
            let mut bars = self
                .index_features
                .lock()
                .map_err(|_| Fail::new("feature_store_lock"))?;
            super::super::observe_feature(&mut bars, key, point.price, point.receipt);
            self.index_context.refresh(key, &point);
        }
        Ok(())
    }

    /// Near-the-money receipts reach the book as they arrive, so the options
    /// strategy decides on them and not on the next ranking pass.
    pub(super) fn commit_pushed_chain(
        &mut self,
        chain: BTreeMap<String, market_feed::Point>,
    ) -> Result<()> {
        let mut moved = false;
        for (key, point) in chain {
            let Some(&index) = self.tradable_by_key.get(&key) else {
                continue;
            };
            let sample = self.scan.samples.entry(key.clone()).or_default();
            if !market_feed::observe_depth(sample, &self.tradable[index], &point)? {
                continue;
            }
            moved = true;
            if let Some(quote) = sample.executable.as_mut() {
                self.p.restore_quote_depth(&key, quote);
            }
        }
        if moved && let Some(run) = self.runs.get_mut(&SleeveId::Options) {
            run.request_observation();
        }
        Ok(())
    }

    fn option_view(&self, now: i64) -> Result<OptionView> {
        let catalog = self
            .p
            .options
            .as_ref()
            .ok_or("option_catalog_unavailable")?;
        let spot = options::spot_quote(&self.index_context, &self.config, now)
            .ok_or("option_spot_unavailable")?;
        let bars = self
            .index_features
            .lock()
            .map_err(|_| Fail::new("feature_store_lock"))?;
        OptionView::capture(catalog, &self.scan, &self.p, &spot, &bars, now)
    }

    /// Call the options strategy on the chain as it stands. A view it cannot
    /// be given is reported by [`Self::option_coverage`], and the next chain
    /// receipt asks again.
    pub(super) fn observe_options(&mut self) -> Result<()> {
        if self.p.halted || self.p.stopped || self.p.closed {
            return Ok(());
        }
        // Only an Active slot calls its strategy; Handoff and Stuck flatten
        // deterministically via protect() without calling the retired strategy.
        if let Some(auth) = self.p.options_authority
            && !matches!(auth, OptionsAuthority::Active { .. })
        {
            return Ok(());
        }
        let Some(run) = self.runs.get_mut(&SleeveId::Options) else {
            return Ok(());
        };
        if run
            .take_observation(&self.db, &self.config, millis())?
            .is_none()
        {
            return Ok(());
        }
        self.refresh_spot()?;
        let now = millis();
        let view = match self.option_view(now) {
            Ok(view) => view,
            Err(error) => {
                if let Some(run) = self.runs.get_mut(&SleeveId::Options) {
                    run.skip_observation(failure_code(error.as_ref()), now);
                }
                return Ok(());
            }
        };
        let frozen = Frozen::options(&self.scan, now, &self.p, view, |key| {
            self.tradable_by_key.get(key).map(|&i| &self.tradable[i])
        });
        if let Some(run) = self.runs.get_mut(&SleeveId::Options) {
            run.start_observation(frozen, &self.p, &millis);
        }
        Ok(())
    }

    /// The options executor as it stands in memory, with its coverage; the
    /// view adds its book rows, the authority and the slots.
    pub(super) fn options_run_status(&mut self) -> Result<OptionsRun> {
        let Some(run) = self.runs.get(&SleeveId::Options) else {
            let configured = self
                .event_config
                .as_ref()
                .is_some_and(|cfg| cfg.runs_sleeve(SleeveId::Options));
            return Ok(OptionsRun::Off { configured });
        };
        let mut status = run.status();
        self.refresh_spot()?;
        status.head["coverage"] = self.option_coverage(millis());
        Ok(OptionsRun::On(status))
    }
}

/// The options sleeve's executor for one published view.
pub(super) enum OptionsRun {
    /// No executor; `configured` says whether the planner names one.
    Off {
        configured: bool,
    },
    On(super::super::strategy_run::RunStatus),
}

impl OptionsRun {
    /// The fields the pi lanes read, without the book rows.
    pub(super) fn head(&self) -> Value {
        match self {
            Self::Off { configured } => json!({
                "enabled": false,
                "reason": configured.then_some("nifty_options_disabled"),
            }),
            Self::On(run) => run.head.clone(),
        }
    }

    /// The options block of `strategy_execution`.
    pub(super) fn json(self, db: &Connection, p: &Portfolio, slots: Value) -> Value {
        let authority = p.options_authority.map(authority_json);
        match self {
            Self::Off { configured } => json!({
                "enabled": false,
                "reason": configured.then_some("nifty_options_disabled"),
                "authority": authority,
                "slots": slots,
            }),
            Self::On(run) => {
                let mut status = run.json(db, p);
                status["authority"] = authority.unwrap_or(Value::Null);
                status["slots"] = slots;
                status
            }
        }
    }
}

/// `options_authority` on the dashboard.
pub(super) fn options_authority(p: &Portfolio, slots: Value) -> Value {
    json!({
        "authority": p.options_authority.map(authority_json).unwrap_or(Value::Null),
        "slots": slots,
    })
}

/// Each options slot's window and the version the library would run in it,
/// read from the strategy library.
pub(super) fn option_slots(c: &Config, base_policy: Option<&ChoicePolicy>) -> Value {
    let schedule = c.sleeves.options.slot_schedule;
    let library = crate::runtime::strategy_library::root(c)
        .ok()
        .map(crate::runtime::strategy_library::Library::at);
    let mut out = serde_json::Map::new();
    for slot in SessionSlot::ALL {
        let window = schedule.window(slot);
        let choice = library.as_ref().zip(base_policy).and_then(|(lib, pol)| {
            crate::runtime::strategy_library::choice::choose(lib, &pol.with_slot(Some(slot))).ok()
        });
        let (strategy_id, basis, reason) = match choice {
            Some(choice) => (
                choice.running.as_ref().map(|r| r.run_id()),
                choice.running.as_ref().map(|r| r.basis()),
                choice.reason,
            ),
            None => (None, None, None),
        };
        let accepted_count = library
            .as_ref()
            .and_then(|lib| lib.selectable_options(Some(slot)).ok())
            .map_or(0, |v| v.len());
        out.insert(
            slot.as_str().to_owned(),
            json!({
                "entry_from": window.entry_from,
                "entry_until": window.entry_until,
                "flatten_at": window.flatten_at,
                "strategy_id": strategy_id,
                "basis": basis,
                "reason": reason,
                "accepted_count": accepted_count,
            }),
        );
    }
    Value::Object(out)
}

impl Controller {
    /// Whether the strategy has anything to act on, and why not.
    fn option_coverage(&self, now: i64) -> Value {
        let view = match self.option_view(now) {
            Ok(view) => view,
            Err(error) => {
                return json!({"state":"waiting","reason":failure_code(error.as_ref())});
            }
        };
        let rows = &view.chain.rows;
        let affordable = rows.iter().filter(|row| row.affordable_lots > 0).count();
        let liquid = rows
            .iter()
            .filter(|row| {
                row.depth_lots >= 1
                    && row.round_trip_cost_bps <= 155.0
                    && row.mid > 0.0
                    && (row.ask_amount.to_f64() - row.bid_amount.to_f64()) / row.mid * 10_000.0
                        <= 85.0
            })
            .count();
        let equity = self
            .p
            .sleeve_equity(SleeveId::Options)
            .map(|e| e.to_f64())
            .unwrap_or(0.0);
        let risk_budget = equity
            * (self.config.sleeves.options.sizing.risk_per_trade_bps as f64 / 10_000.0)
            * 0.95;
        let stop_bps = self
            .runs
            .get(&SleeveId::Options)
            .and_then(|run| run.active_stop_bps())
            .unwrap_or(2400.0);
        let slip_bps = self
            .p
            .costs
            .as_ref()
            .map_or(5.0, |costs| costs.slippage_bps.amount().to_f64());
        let risk_affordable = rows
            .iter()
            .filter(|row| {
                if row.affordable_lots == 0 || risk_budget <= 0.0 {
                    return false;
                }
                let ask = row.ask_amount.to_f64();
                let risk_frac = (stop_bps + 50.0 + row.round_trip_cost_bps + slip_bps) / 10_000.0;
                (row.lot_size as f64) * ask * risk_frac <= risk_budget
            })
            .count();
        let weekly = self.option_universe.as_ref().map(|u| u.weekly).or_else(|| {
            self.p
                .options
                .as_ref()
                .and_then(|c| c.contracts.values().next().map(|k| k.weekly))
        });
        let reason = if view.chain.expiry_day {
            Some("option_expiry_day")
        } else if rows.is_empty() {
            Some("option_quotes_stale")
        } else if affordable == 0 {
            Some("option_lot_unaffordable")
        } else if risk_affordable == 0 {
            Some("option_risk_below_lot")
        } else {
            None
        };
        json!({
            "state": if reason.is_some() { "waiting" } else { "ready" },
            "reason": reason,
            "spot": view.chain.spot,
            "spot_age_ms": view.chain.spot_age_ms,
            "spot_minutes": view.spot_bars.len(),
            // A restart the archive could not rebuild loses earlier bars, so a strategy that needs the
            // opening range cannot enter when this is after the open.
            "spot_bars_from": view.spot_bars.first().map(|bar| {
                format!("{:02}:{:02}", bar.minute / 60, bar.minute % 60)
            }),
            "expiry": view.chain.expiry,
            "weekly": weekly,
            "days_to_expiry": view.chain.days_to_expiry,
            "dte_above_7": view.chain.days_to_expiry > 7,
            "fresh_contracts": rows.len(),
            "affordable_contracts": affordable,
            "liquid_contracts": liquid,
            "risk_affordable_contracts": risk_affordable,
            "entries_today": view.entries_today,
        })
    }
}

fn authority_json(authority: OptionsAuthority) -> Value {
    json!({
        "state": authority.state_name(),
        "slot": authority.slot().map(SessionSlot::as_str),
        "generation": authority.generation(),
        "since_ms": authority.since_ms(),
    })
}
