//! What the options strategy is called on: the near-the-money chain and spot.
use super::super::strategy_run::Frozen;
use super::*;
use crate::runtime::options::{
    chain,
    strategy_view::{OptionView, STRIKES_NEAR},
};
use nivra_core::book::SleeveId;
use serde_json::{Value, json};

/// The options executor for a policy that names an options reference, on a
/// book with the option mandate. The sleeve has no entry writer otherwise.
pub(super) fn runner(
    c: &Config,
    cfg: Option<&planner::PlannerConfig>,
    notify: Notify,
) -> Result<Option<super::super::strategy_run::StrategyRun>> {
    let Some(cfg) = cfg.filter(|cfg| cfg.runs_options(c)) else {
        return Ok(None);
    };
    Ok(Some(super::super::strategy_run::StrategyRun::new(
        crate::runtime::strategy_library::Library::at(crate::runtime::strategy_library::root(c)?),
        cfg.effective_strategy_worker(),
        cfg.sleeve_policy(SleeveId::Options)?,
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
        let Ok(view) = self.option_view(now) else {
            return Ok(());
        };
        let frozen = Frozen::options(&self.scan, now, &self.p, view, |key| {
            self.tradable_by_key.get(key).map(|&i| &self.tradable[i])
        });
        if !frozen.quotes.is_empty()
            && let Some(run) = self.runs.get_mut(&SleeveId::Options)
        {
            run.start(frozen, &self.p, &millis);
        }
        Ok(())
    }

    /// The options executor's block of `strategy_execution`.
    pub(super) fn option_strategy_status(&mut self) -> Result<Value> {
        let Some(run) = self.runs.get(&SleeveId::Options) else {
            let configured = self
                .event_config
                .as_ref()
                .is_some_and(|cfg| cfg.runs_sleeve(SleeveId::Options));
            return Ok(json!({
                "enabled": false,
                "reason": configured.then_some("nifty_options_disabled"),
            }));
        };
        let mut status = run.status(&self.db, &self.p);
        self.refresh_spot()?;
        status["coverage"] = self.option_coverage(millis());
        Ok(status)
    }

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
        let reason = if view.chain.expiry_day {
            Some("option_expiry_day")
        } else if rows.is_empty() {
            Some("option_quotes_stale")
        } else if affordable == 0 {
            Some("option_lot_unaffordable")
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
            "fresh_contracts": rows.len(),
            "affordable_contracts": affordable,
            "entries_today": view.entries_today,
        })
    }
}
