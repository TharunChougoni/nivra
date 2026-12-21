use super::super::strategy_run::Frozen;
use super::*;
use crate::runtime::strategy::selection::{REFRESH_MS, Selection, executable};
use nivra_core::market::MAX_FINANCIAL_AGE_MS;

/// Full-depth authority is tied to the receipt that passed the tick grid.
/// REST depth has its own index and can drive calls while the feed is down.
#[derive(Default)]
pub(super) struct Inputs {
    selection: Selection,
    selected_for: Option<String>,
    refreshed_at: Option<i64>,
    pinned: BTreeSet<String>,
    last_notify_chain: Vec<String>,
    pushed: BTreeMap<String, (i64, i64)>,
    rest: BTreeMap<String, (i64, i64)>,
}

fn clock(quote: &Quote) -> (i64, i64) {
    (quote.source, quote.receipt)
}

/// What a held receipt that only moves marks leaves unchanged: everything
/// the book persists except position marks and the equity high-water marks.
/// Any difference is a fill, exit, halt, trailed stop or health change.
#[derive(PartialEq)]
struct Durable {
    fills: usize,
    settlements: usize,
    allocations: usize,
    cash: nivra_core::finance::Amount,
    flags: [bool; 3],
    health: String,
    positions: Vec<nivra_core::execution::Position>,
    risk: Option<nivra_core::risk::RiskState>,
}

impl Durable {
    fn of(p: &Portfolio) -> Self {
        Self {
            fills: p.fills.len(),
            settlements: p.settlements.len(),
            allocations: p.allocations.len(),
            cash: p.cash,
            flags: [p.halted, p.stopped, p.closed],
            health: p.health.clone(),
            positions: p
                .positions
                .values()
                .map(|position| nivra_core::execution::Position {
                    mark: position.entry,
                    marked_at: 0,
                    ..position.clone()
                })
                .collect(),
            risk: p.risk.clone().map(|mut risk| {
                risk.high_water = nivra_core::finance::Amount::ZERO;
                risk
            }),
        }
    }
}

impl Inputs {
    fn matches(index: &BTreeMap<String, (i64, i64)>, scan: &Scanner, key: &str, now: i64) -> bool {
        executable(scan, key, now).is_some_and(|quote| index.get(key) == Some(&clock(&quote)))
    }

    fn covered(&self, scan: &Scanner, key: &str, now: i64, full: bool) -> bool {
        if full {
            Self::matches(&self.pushed, scan, key, now) || Self::matches(&self.rest, scan, key, now)
        } else {
            Self::matches(&self.rest, scan, key, now)
        }
    }

    pub(super) fn next_refresh(&self, now: i64) -> i64 {
        self.refreshed_at
            .map_or(now, |at| at.saturating_add(REFRESH_MS))
    }

    fn refresh_due(&self, now: i64, active: bool, ranked: bool) -> bool {
        self.refreshed_at.is_none()
            || if active {
                now >= self.next_refresh(now)
            } else {
                ranked
            }
    }

    pub(super) fn selected_for(&self, strategy: Option<&str>) -> bool {
        self.selected_for.as_deref() == strategy
    }

    pub(super) fn selection(&self) -> &[String] {
        self.selection.keys()
    }

    pub(super) fn coverage(&self, scan: &Scanner, now: i64, full: bool) -> serde_json::Value {
        let nominated = self.selection.nominees().count();
        let covered = self
            .selection
            .nominees()
            .filter(|key| self.covered(scan, key, now, full))
            .count();
        let fresh_prospects = self
            .selection
            .keys()
            .iter()
            .filter(|key| self.covered(scan, key, now, full))
            .count();
        serde_json::json!({
            "nominated": nominated,
            "covered": covered,
            "fresh_prospects": fresh_prospects,
            "source": if full { "full" } else { "rest" }
        })
    }

    fn observe_prospect(
        &mut self,
        scan: &mut Scanner,
        instrument: &Instrument,
        point: &market_feed::Point,
        settings: &market_feed::Settings,
        now: i64,
    ) -> Result<bool> {
        if !market_feed::observe_point(scan, instrument, point, settings, now, Some(point.receipt))?
        {
            return Ok(false);
        }
        let key = &instrument.key;
        if let Some(quote) = executable(scan, key, now) {
            self.pushed.insert(key.clone(), clock(&quote));
            Ok(true)
        } else {
            self.pushed.remove(key);
            Ok(false)
        }
    }

    pub(super) fn rest_read(
        &mut self,
        scan: &Scanner,
        instruments: &[Instrument],
        receipt: i64,
        now: i64,
    ) -> bool {
        let mut relevant = false;
        for instrument in instruments {
            let key = &instrument.key;
            if let Some(quote) = executable(scan, key, now).filter(|quote| quote.receipt == receipt)
                && self.rest.get(key) != Some(&clock(&quote))
            {
                self.rest.insert(key.clone(), clock(&quote));
                relevant |= self.pinned.contains(key) || self.selection.keys().contains(key);
            }
        }
        relevant
    }
}

impl Controller {
    pub(super) fn strategy_promotion_at(&self, now: i64) -> Option<i64> {
        self.runs.get(&SleeveId::CashIntraday)?.desired_id()?;
        Some(self.strategy_inputs.next_refresh(now))
    }

    /// Socket B streams the shortlist's depth.
    pub(super) fn full_strategy_depth(&self) -> bool {
        self.feed_full_live
    }

    pub(in crate::runtime::wide) fn reconcile_strategy_inputs(
        &mut self,
        now: i64,
        ranked: bool,
    ) -> Result<bool> {
        let inputs = &mut self.strategy_inputs;
        let runs_options = self.runs.contains_key(&SleeveId::Options);
        let notify_chain = if runs_options {
            option_inputs::strategy_keys(&self.p, &self.index_context, &self.config)
        } else {
            Vec::new()
        };
        let chain_shifted = inputs.last_notify_chain != notify_chain;
        let run = self.runs.get_mut(&SleeveId::CashIntraday);
        let id = run.as_ref().and_then(|run| run.desired_id());
        let switched = inputs.selected_for.as_deref() != id;
        let pinned_keys = || {
            self.p
                .positions
                .keys()
                .chain(self.pending_swing_keys.iter())
        };
        let pinned_count = self.p.positions.len()
            + self
                .pending_swing_keys
                .iter()
                .filter(|key| !self.p.positions.contains_key(*key))
                .count();
        let held_changed = inputs.pinned.len() != pinned_count
            || pinned_keys().any(|key| !inputs.pinned.contains(key));
        if !switched
            && !held_changed
            && !chain_shifted
            && !inputs.refresh_due(now, id.is_some(), ranked)
        {
            return Ok(false);
        }
        if switched {
            inputs.selected_for = id.map(str::to_owned);
            inputs.selection.clear();
        }
        if held_changed {
            inputs.pinned = pinned_keys().cloned().collect();
        }
        inputs.last_notify_chain = notify_chain.clone();
        let slots = self
            .feed_worker
            .as_ref()
            .map_or(20, |worker| worker.settings.shortlist_size);
        let previous = inputs.selection.keys().to_vec();
        inputs.selection.refresh(
            &self.scan,
            now,
            run.as_ref().and_then(|run| run.screen()),
            &inputs.pinned,
            self.depth_candidates.iter().map(|(key, _)| key.as_str()),
            slots.saturating_sub(inputs.pinned.len()),
        );
        inputs.refreshed_at = Some(now);

        let selected = inputs.selection.keys();
        inputs
            .pushed
            .retain(|key, _| inputs.pinned.contains(key) || selected.contains(key));
        inputs
            .rest
            .retain(|key, _| inputs.pinned.contains(key) || selected.contains(key));
        let streaming = self.feed_full_live;
        if let Some(worker) = &self.feed_worker {
            let held = super::held_and_swing_instruments(
                &self.p,
                &self.pending_swing_keys,
                &self.tradable_by_key,
                &self.tradable,
            );
            worker.set_full_demand(market_feed::Demand {
                held: &held,
                chain: &self.option_instruments,
                ranked: selected.to_vec(),
                tape: self.tape.watched().cloned().collect(),
                notify_strategy: id.is_some(),
                notify_chain,
            })?;
        }
        if let Some(run) = run
            && (switched
                || selected.iter().any(|key| {
                    !previous.contains(key) && inputs.covered(&self.scan, key, now, streaming)
                }))
        {
            run.request_observation();
        }
        Ok(true)
    }

    /// Stage the pushed receipts the feed accepted, in one durable spool
    /// transaction. A spool that cannot take them is evidence debt: one gap
    /// row records the count, not a silent loss.
    fn stage_pushed(&mut self, envelopes: Vec<String>, dropped: u64) -> Result<()> {
        let staged = match self.archive.as_ref() {
            Some(writer) => writer.stage_batch(&envelopes).unwrap_or(0),
            None => 0,
        };
        let refused = u64::try_from(envelopes.len().saturating_sub(staged)).unwrap_or(u64::MAX);
        let failed = dropped.saturating_add(refused);
        if failed > 0 {
            let dropped = usize::try_from(failed).unwrap_or(usize::MAX);
            self.tape_gap(millis(), "archive_push_gap", dropped)?;
        }
        Ok(())
    }

    pub(super) fn commit_pushed_depth(&mut self) -> Result<()> {
        let Some(worker) = &self.feed_worker else {
            return Ok(());
        };
        let updates = worker.drain_depth()?;
        let settings = worker.settings.clone();
        let (pushed, pushed_dropped) = worker.drain_archive()?;
        // Stage every accepted pushed receipt before the book can act on it,
        // through the same spool and batched writer as a REST receipt.
        self.stage_pushed(pushed, pushed_dropped)?;
        if updates.reconnected {
            self.strategy_inputs.pushed.clear();
        }
        if updates.held_dropped > 0 {
            // The queue kept the newest frames; this forces a full held read so
            // protection still sees a complete, current quote set.
            self.last_protection_read = 0;
            self.tape_gap(millis(), "held_depth_queue_full", updates.held_dropped)?;
        }
        let mut cash_changed = false;
        let mut options_changed = false;
        if !updates.held.is_empty() {
            let before = Durable::of(&self.p);
            let mut newest_held = None;
            let mut held_samples = BTreeMap::new();
            for (key, point) in updates.held {
                let Some(instrument) = self
                    .p
                    .positions
                    .get(&key)
                    .map(|position| &position.instrument)
                    .or_else(|| {
                        self.tradable_by_key
                            .get(&key)
                            .map(|&index| &self.tradable[index])
                    })
                else {
                    continue;
                };
                let now = millis();
                let sample = held_samples
                    .entry(key.clone())
                    .or_insert_with(|| self.scan.samples.get(&key).cloned().unwrap_or_default());
                if !market_feed::observe_depth(sample, instrument, &point)? {
                    continue;
                }
                let Some(quote) = sample
                    .executable
                    .as_ref()
                    .filter(|quote| quote.fresh(now, MAX_FINANCIAL_AGE_MS))
                else {
                    continue;
                };
                let touch_live = quote.bid_units > 0 && quote.ask_units > 0;
                if let Some(position) = self.p.positions.get(&key) {
                    match position.sleeve {
                        SleeveId::CashIntraday => cash_changed |= touch_live,
                        SleeveId::Options => options_changed |= touch_live,
                        SleeveId::CashSwing => {}
                    }
                }
                if !self.p.positions.contains_key(&key) {
                    if let Some(quote) = sample.executable.as_mut() {
                        self.p.restore_quote_depth(&key, quote);
                    }
                    continue;
                }
                // The receipt applies to the book in place: a failure leaves
                // it as it was and stops the controller before any write.
                let remaining = apply_protection_receipt(
                    &mut self.p,
                    ProtectionReceipt {
                        session: self.config.session,
                        at_ms: now,
                        expiry_cutoff_minute: None,
                    },
                    BTreeMap::from([(key.clone(), quote.clone())]),
                )?
                .remaining_quotes;
                sample.executable = remaining.into_values().next();
                newest_held = Some(point.receipt);
            }
            if let Some(receipt) = newest_held {
                // A fill, exit, halt or protection change is written before
                // the pass moves on; marks alone checkpoint every 30s without
                // rewriting ledger tables or ticks.
                let now = millis();
                if Durable::of(&self.p) != before {
                    self.persist_book(now, Some(receipt), None, "pushed_protection")?;
                } else if now.saturating_sub(self.last_book_write) >= super::MARK_CHECKPOINT_MS {
                    self.checkpoint_marks(now)?;
                }
            }
            self.scan.samples.extend(held_samples);
        }

        for (key, point) in updates.prospects {
            if !self.strategy_inputs.selection().contains(&key) {
                continue;
            }
            let Some(&index) = self.tradable_by_key.get(&key) else {
                continue;
            };
            let now = millis();
            let accepted = self.strategy_inputs.observe_prospect(
                &mut self.scan,
                &self.tradable[index],
                &point,
                &settings,
                now,
            )?;
            cash_changed |= accepted;
            if accepted
                && let Some(quote) = self
                    .scan
                    .samples
                    .get_mut(&key)
                    .and_then(|sample| sample.executable.as_mut())
            {
                self.p.restore_quote_depth(&key, quote);
            }
        }
        if cash_changed && let Some(run) = self.runs.get_mut(&SleeveId::CashIntraday) {
            run.request_observation();
        }
        if options_changed && let Some(run) = self.runs.get_mut(&SleeveId::Options) {
            run.request_observation();
        }
        self.commit_pushed_chain(updates.chain)
    }

    pub(super) fn observe_strategy(&mut self) -> Result<()> {
        let full = self.full_strategy_depth();
        let Some(run) = self.runs.get_mut(&SleeveId::CashIntraday) else {
            return Ok(());
        };
        if self.p.halted || self.p.stopped || self.p.closed || self.universe.is_none() {
            return Ok(());
        }
        let now = millis();
        if let Some(top_n) = run.take_observation(&self.db, &self.config, now)? {
            let frozen = Frozen::capture(
                &self.scan,
                now,
                top_n,
                &self.p,
                &self.strategy_inputs.selection,
                |key| self.tradable_by_key.get(key).map(|&i| &self.tradable[i]),
                |key| self.strategy_inputs.covered(&self.scan, key, now, full),
            );
            run.start_observation(frozen, &self.p, &millis);
        }
        Ok(())
    }
}
