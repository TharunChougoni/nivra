//! Nightly `cash_swing` CNC rebalance plan generation from official archive
//! daily bars. Replays an `archive_bars_luau_v1` strategy from a fixed anchor
//! date through `basis_date` on `basis_date`'s adjusted bar basis using the
//! live CNC rules (sells-first, 80% same-day sale credit, `CostStack::settle`)
//! and emits the replay book's final pending orders as all-or-nothing
//! [`SwingRebalanceOrder`]s alongside holding tracking diffs. A live lot the
//! replay book does not hold gets a sell, so a version switch never strands
//! the outgoing version's lots.

use super::{
    Bar, BarSnapshotBuilder, BarUnit, BarWindow, Result, Split,
    book::Book,
    sha256,
    simulation::{MarketTracker, strategy_batch},
};
use chrono::NaiveDate;
use nivra_core::{
    book::{SwingRebalanceOrder, SwingRebalancePlan, reconcile_swing_holdings},
    corporate::PriceBasis,
    finance::{Amount, CostStack, Side},
    time::ist_date_opt,
};
use nivra_luau::luau::{
    BAR_MEMORY_LIMIT,
    bar::{BarVm, BarWorkerInit},
};
use nivra_store::market_archive::{ArchiveClient, ReleaseRef};
use serde_json::Value;
use std::{collections::BTreeMap, time::Duration};

/// Inputs to generate one nightly CNC swing rebalance plan.
pub struct SwingPlanInput<'a> {
    pub plan_date: NaiveDate,
    pub anchor_date: NaiveDate,
    pub basis_date: NaiveDate,
    pub strategy_id: &'a str,
    pub source: &'a str,
    pub params: &'a Value,
    pub capital: Amount,
    pub costs: &'a CostStack,
    pub sale_credit_bps: u32,
    pub wall_ms: u64,
    pub live_holdings: &'a BTreeMap<String, u64>,
}

struct SwingPlanReplay<'a> {
    input: &'a SwingPlanInput<'a>,
    snapshot: BarSnapshotBuilder,
    keys: Vec<String>,
    last_close: BTreeMap<usize, i64>,
    last_bar_day: BTreeMap<usize, NaiveDate>,
    last_day: Option<NaiveDate>,
    book: Book<'a>,
    vm: BarVm,
    market: MarketTracker,
    first: bool,
}

impl<'a> SwingPlanReplay<'a> {
    fn new(input: &'a SwingPlanInput<'a>) -> Result<Self> {
        if input.capital <= Amount::ZERO
            || input.anchor_date > input.basis_date
            || input.plan_date <= input.basis_date
            || !(1..=10_000).contains(&input.sale_credit_bps)
        {
            return Err("swing_plan_request_invalid".into());
        }
        input.costs.validate()?;
        let book = Book::new_with_policy(input.capital, input.costs, None, input.sale_credit_bps);
        let vm = BarVm::new(&BarWorkerInit {
            source: input.source.to_owned(),
            params_json: input.params.to_string(),
            memory_limit: BAR_MEMORY_LIMIT as u64,
            wall_ms: input.wall_ms.max(1_000),
        })?;
        Ok(Self {
            input,
            snapshot: BarSnapshotBuilder::default(),
            keys: Vec::new(),
            last_close: BTreeMap::new(),
            last_bar_day: BTreeMap::new(),
            last_day: None,
            book,
            vm,
            market: MarketTracker::default(),
            first: true,
        })
    }

    fn on_batch(&mut self, at: i64, keys: &[String], bars: &[Bar]) -> Result<()> {
        let day = ist_date_opt(at).ok_or("archive_bars_time_invalid")?;
        if day < self.input.anchor_date || day > self.input.basis_date {
            return Ok(());
        }
        if self.keys.is_empty() && !keys.is_empty() {
            self.keys = keys.to_vec();
        }
        self.snapshot.push(at, keys, bars);
        self.last_day = Some(day);
        self.book.on_open(at, keys, bars)?;
        for bar in bars {
            self.last_close.insert(bar.instrument, bar.close);
            self.last_bar_day.insert(bar.instrument, day);
        }
        // Exclude NSE ETFs (`NSE_EQ|INF*`, e.g., liquid/debt ETFs) from equity
        // swing selection while keeping `last_close` above so any carried ETF
        // lot still gets an explicit orphan sell order at the open.
        let equity_bars: Vec<Bar> = bars
            .iter()
            .copied()
            .filter(|bar| {
                keys.get(bar.instrument)
                    .is_some_and(|key| !key.starts_with("NSE_EQ|INF"))
            })
            .collect();
        let execution = self.book.execution(self.first)?;
        self.first = false;
        let market = self.market.observe(&equity_bars);
        let batch = strategy_batch(
            at,
            Split::Test,
            &equity_bars,
            false,
            Some(execution),
            Some(market),
        );
        let targets = self.vm.on_bars(&batch)?;
        self.book.orders(at, &equity_bars, targets)?;
        Ok(())
    }

    fn finish(self) -> Result<SwingRebalancePlan> {
        if self.last_day != Some(self.input.basis_date) {
            return Err("swing_plan_bars_incomplete".into());
        }
        let snapshot = self.snapshot.finish();
        let replay_holdings = self.book.held_units();
        let (replay_cash, replay_unsettled) = self.book.cash();
        let mut orders = Vec::new();
        for (instrument, target_units) in self.book.pending_targets() {
            let symbol = self
                .keys
                .get(instrument)
                .ok_or("swing_plan_symbol_missing")?
                .clone();
            let reference_paise = *self
                .last_close
                .get(&instrument)
                .ok_or("swing_plan_reference_missing")?;
            let held = replay_holdings.get(&symbol).copied().unwrap_or(0);
            // v1 swing rebalance orders are all-or-nothing: a buy opens a flat
            // symbol; a sell closes the entire held lot.
            let order = if target_units == 0 {
                if held == 0 {
                    continue;
                }
                SwingRebalanceOrder {
                    symbol,
                    side: Side::Sell,
                    units: held,
                    reference_paise,
                }
            } else {
                if held != 0 {
                    continue;
                }
                SwingRebalanceOrder {
                    symbol,
                    side: Side::Buy,
                    units: target_units,
                    reference_paise,
                }
            };
            order.validate().map_err(|e| e.0)?;
            orders.push(order);
        }
        // A live lot this replay book does not hold, such as one the
        // previous swing version bought, has no exit in the replay. The
        // replay cannot adopt a lot it never bought, so the plan sells it
        // whole at the open, gated against its basis close.
        for (symbol, &units) in self.input.live_holdings {
            if units == 0
                || replay_holdings.get(symbol).is_some_and(|&held| held > 0)
                || orders.iter().any(|order| &order.symbol == symbol)
            {
                continue;
            }
            let instrument = self
                .keys
                .iter()
                .position(|key| key == symbol)
                .ok_or("swing_plan_orphan_reference_missing")?;
            let reference_paise = *self
                .last_close
                .get(&instrument)
                .ok_or("swing_plan_orphan_reference_missing")?;
            let order = SwingRebalanceOrder {
                symbol: symbol.clone(),
                side: Side::Sell,
                units,
                reference_paise,
            };
            order.validate().map_err(|e| e.0)?;
            orders.push(order);
        }
        // Catch-up buys: when the live book is flat in a symbol the replay book
        // still holds (and is not exiting in `pending_targets`), emit an opening
        // buy so a fresh book or strategy switch aligns with the model portfolio
        // instead of sitting idle in cash until the next rotation. Scale down
        // proportionally if the replay portfolio appreciated above live capital.
        let capital_paise = u128::try_from(
            self.input
                .capital
                .checked_floor_ratio(Amount::from_paise(1))?,
        )?;
        let mut replay_value_paise = 0_u128;
        for (symbol, &held) in &replay_holdings {
            if held == 0 {
                continue;
            }
            if let Some(instrument) = self.keys.iter().position(|key| key == symbol)
                && let Some(&close) = self.last_close.get(&instrument)
                && close > 0
            {
                replay_value_paise =
                    replay_value_paise.saturating_add(u128::from(held) * close as u128);
            }
        }
        for (symbol, &held) in &replay_holdings {
            if held == 0 || orders.iter().any(|order| &order.symbol == symbol) {
                continue;
            }
            let Some(instrument) = self.keys.iter().position(|key| key == symbol) else {
                continue;
            };
            if self.last_bar_day.get(&instrument) != Some(&self.input.basis_date) {
                continue;
            }
            let Some(&reference_paise) = self.last_close.get(&instrument).filter(|&&c| c > 0)
            else {
                continue;
            };
            let target = if replay_value_paise > capital_paise && replay_value_paise > 0 {
                u64::try_from(u128::from(held).saturating_mul(capital_paise) / replay_value_paise)
                    .unwrap_or(0)
            } else {
                held
            };
            let live = self.input.live_holdings.get(symbol).copied().unwrap_or(0);
            if target <= live {
                continue;
            }
            let units = target - live;
            let order = SwingRebalanceOrder {
                symbol: symbol.clone(),
                side: Side::Buy,
                units,
                reference_paise,
            };
            order.validate().map_err(|e| e.0)?;
            orders.push(order);
        }
        // Order sells before buys deterministically in the plan itself.
        orders.sort_by(|a, b| {
            let rank = |side: Side| match side {
                Side::Sell => 0_u8,
                Side::Buy => 1_u8,
            };
            (rank(a.side), &a.symbol).cmp(&(rank(b.side), &b.symbol))
        });
        let tracking_diffs = reconcile_swing_holdings(self.input.live_holdings, &replay_holdings);
        let digest_payload = serde_json::json!({
            "plan_date": self.input.plan_date,
            "basis_date": self.input.basis_date,
            "strategy_id": self.input.strategy_id,
            "bars_digest": snapshot.ordered_sha256,
            "orders": orders,
        });
        let plan_digest = sha256(&serde_json::to_vec(&digest_payload)?);
        Ok(SwingRebalancePlan {
            plan_date: self.input.plan_date,
            basis_date: self.input.basis_date,
            strategy_id: self.input.strategy_id.to_owned(),
            bars_digest: snapshot.ordered_sha256,
            plan_digest,
            orders,
            replay_holdings,
            replay_cash,
            replay_unsettled,
            tracking_diffs,
        })
    }
}

/// Replay official daily bar batches from `anchor_date..=basis_date` and build
/// the nightly `SwingRebalancePlan`. Fails closed with
/// `swing_plan_bars_incomplete` if `basis_date` is not the final bar date in
/// the supplied batches.
pub fn replay_swing_plan_from_batches(
    input: &SwingPlanInput<'_>,
    keys: &[String],
    batches: &[(i64, Vec<Bar>)],
) -> Result<SwingRebalancePlan> {
    let mut replay = SwingPlanReplay::new(input)?;
    for (at, bars) in batches {
        replay.on_batch(*at, keys, bars)?;
    }
    replay.finish()
}

/// Generate one nightly `SwingRebalancePlan` by reading official daily bars
/// from the TimescaleDB archive (`public.daily_bars` or a pinned
/// `research_history` release) adjusted to `basis_date`'s basis.
pub fn generate_swing_plan(
    db: &mut ArchiveClient,
    release: Option<&ReleaseRef>,
    input: &SwingPlanInput<'_>,
) -> Result<SwingRebalancePlan> {
    let window = BarWindow {
        unit: BarUnit::Day,
        from: input.anchor_date,
        to: input.basis_date,
        instruments: None,
        price_basis: PriceBasis::default(),
    };
    let mut replay = SwingPlanReplay::new(input)?;
    let budget = Duration::from_millis(input.wall_ms.max(1_000));
    let coverage = nivra_store::market_archive::read_source_batches(
        db,
        release,
        &window,
        budget,
        |at, keys, bars| replay.on_batch(at, keys, bars),
    )?;
    if coverage.last_day != Some(input.basis_date) {
        return Err("swing_plan_bars_incomplete".into());
    }
    replay.finish()
}
