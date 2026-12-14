//! The trusted paper book one split of a bar run fills, marks and reports.
use super::*;
use nivra_luau::luau::bar::{BarExecution, BarPosition};

#[derive(Clone, Copy)]
struct Pending {
    at: i64,
    units: u64,
}

#[derive(Clone)]
struct Position {
    key: String,
    units: u64,
    paid: Amount,
    mark: i64,
    /// The fill that created this holding. A position cannot exist without
    /// one; the report repeats this evidence per holding.
    entry_paise: i64,
    fill_bar_ms: i64,
}

#[derive(Serialize)]
struct Holding {
    key: String,
    units: u64,
    entry_paise: i64,
    mark_paise: i64,
    fill_bar_ms: i64,
}

/// Book-wide fills reconcile to round trips and still-open holdings. A
/// non-zero `unmatched_fills` would mean a holding without a recorded fill.
#[derive(Serialize)]
struct Reconciliation {
    book_fills: u64,
    book_round_trip_fills: u64,
    open_position_fills: usize,
    unmatched_fills: i64,
}

#[derive(Serialize)]
struct Fill {
    key: String,
    signal_bar_ms: i64,
    fill_bar_ms: i64,
    side: Side,
    units: u64,
    open_paise: i64,
    price: Price,
    fee: Money,
}

#[derive(Serialize)]
pub(super) struct Summary {
    bars: usize,
    pub(super) batches: usize,
    first_bar_ms: i64,
    last_bar_ms: i64,
    signals: u64,
    unfilled_signals: usize,
    rejected_signals: u64,
    fills: u64,
    pub(super) closed_trades: u64,
    pub(super) active_sessions: u32,
    pub(super) open_positions: usize,
    pub(super) qualification_net_pnl: Option<Amount>,
    daily_equity: Vec<(chrono::NaiveDate, Amount)>,
    traded_notional: Amount,
    fees: Amount,
    realized_net_pnl: Amount,
    mark_to_market_pnl: Amount,
    /// Largest marked equity fall from the running peak at any batch.
    pub(super) max_drawdown_bps: i64,
    peak_exposure_bps: i64,
    /// Change in marked equity per IST date, flat dates included.
    daily_net_pnl: Vec<(chrono::NaiveDate, Amount)>,
    fill_sample: Vec<Fill>,
    /// Every open holding carries the fill that created it. A bounded sample
    /// keeps a wide book inside the report limit; `holdings_total` counts all.
    holdings: Vec<Holding>,
    holdings_total: usize,
    reconciliation: Reconciliation,
}

/// Per-split series kept beside the report for offline benches. It is not
/// serialized, so the report bytes and hash do not depend on it.
pub struct Trace {
    /// Mark-to-market equity after the last batch of each IST date, oldest first.
    pub daily_equity: Vec<(chrono::NaiveDate, Amount)>,
    /// Sum of filled notional on both sides.
    pub traded_notional: Amount,
}

pub(super) struct Book<'a> {
    costs: &'a CostStack,
    spread: Option<(&'a SpreadModel, SpreadScale)>,
    sale_credit_bps: u32,
    capital: Amount,
    /// Marked equity at the start of this reporting interval. It equals
    /// `capital` at a split start and the carried equity at a fold boundary.
    opening_equity: Amount,
    /// Spendable cash: settled cash plus same-day CNC buy-only sale credit.
    cash: Amount,
    /// Delivery CNC sale holdback (e.g., 20%) waiting to settle on the next
    /// session date. Included in equity/NAV but not spendable until settled.
    unsettled_proceeds: Amount,
    unsettled_day: Option<chrono::NaiveDate>,
    peak_equity: Amount,
    pending: BTreeMap<usize, Pending>,
    held: BTreeMap<usize, Position>,
    last_fill_day: Option<chrono::NaiveDate>,
    total_fills: u64,
    total_closed_trades: u64,
    pub(super) summary: Summary,
    trace: Trace,
}

impl Default for Trace {
    fn default() -> Self {
        Self {
            daily_equity: Vec::new(),
            traded_notional: Amount::ZERO,
        }
    }
}

impl Trace {
    pub(super) fn append(&mut self, next: Trace) -> Result<()> {
        self.daily_equity.extend(next.daily_equity);
        self.traded_notional = self.traded_notional.checked_add(next.traded_notional)?;
        Ok(())
    }
}

/// The stable positive number a strategy knows an instrument by. Instruments
/// are in key order, so ids sort as keys do.
pub(super) fn instrument_id(instrument: usize) -> i64 {
    instrument as i64 + 1
}

fn inr(paise: i64) -> Result<Amount> {
    Ok(Amount::from_integer(paise).checked_mul(Amount::parse("0.01")?)?)
}

impl<'a> Book<'a> {
    #[cfg(test)]
    pub(super) fn new(capital: Amount, costs: &'a CostStack) -> Self {
        Self::new_with_policy(capital, costs, None, DEFAULT_CNC_SALE_CREDIT_BPS)
    }

    pub(super) fn new_with_policy(
        capital: Amount,
        costs: &'a CostStack,
        spread: Option<(&'a SpreadModel, SpreadScale)>,
        sale_credit_bps: u32,
    ) -> Self {
        Self {
            costs,
            spread,
            sale_credit_bps,
            capital,
            opening_equity: capital,
            cash: capital,
            unsettled_proceeds: Amount::ZERO,
            unsettled_day: None,
            peak_equity: capital,
            pending: BTreeMap::new(),
            held: BTreeMap::new(),
            last_fill_day: None,
            total_fills: 0,
            total_closed_trades: 0,
            summary: Summary {
                bars: 0,
                batches: 0,
                first_bar_ms: 0,
                last_bar_ms: 0,
                signals: 0,
                unfilled_signals: 0,
                rejected_signals: 0,
                fills: 0,
                active_sessions: 0,
                closed_trades: 0,
                open_positions: 0,
                qualification_net_pnl: None,
                daily_equity: Vec::new(),
                traded_notional: Amount::ZERO,
                fees: Amount::ZERO,
                realized_net_pnl: Amount::ZERO,
                mark_to_market_pnl: Amount::ZERO,
                max_drawdown_bps: 0,
                peak_exposure_bps: 0,
                daily_net_pnl: Vec::new(),
                fill_sample: Vec::new(),
                holdings: Vec::new(),
                holdings_total: 0,
                reconciliation: Reconciliation {
                    book_fills: 0,
                    book_round_trip_fills: 0,
                    open_position_fills: 0,
                    unmatched_fills: 0,
                },
            },
            trace: Trace::default(),
        }
    }

    fn equity(&self) -> Result<Amount> {
        let total_cash = self.cash.checked_add(self.unsettled_proceeds)?;
        self.held.values().try_fold(total_cash, |value, p| {
            Ok(value.checked_add(inr(p.mark)?.checked_mul(Amount::from_unsigned(p.units))?)?)
        })
    }

    fn settle_if_due(&mut self, day: chrono::NaiveDate) -> Result<()> {
        if self.unsettled_day.is_some_and(|sold| day > sold) {
            self.cash = self.cash.checked_add(self.unsettled_proceeds)?;
            self.unsettled_proceeds = Amount::ZERO;
            self.unsettled_day = None;
        }
        Ok(())
    }

    fn fill(&mut self, key: &str, bar: &Bar, at: i64, order: Pending) -> Result<()> {
        if order.at >= at {
            return Err("archive_bars_noncausal_fill".into());
        }
        if [bar.open, bar.high, bar.low, bar.close]
            .iter()
            .any(|price| *price <= 0)
        {
            return Err(market_archive::ZERO_PRICE_BAR.into());
        }
        let buy = order.units != 0;
        let side = if buy { Side::Buy } else { Side::Sell };
        let units = match (buy, self.held.get(&bar.instrument)) {
            (true, None) => order.units,
            (false, Some(position)) => position.units,
            _ => {
                self.summary.rejected_signals += 1;
                return Ok(());
            }
        };
        let tick = Price::try_from(inr(1)?)?;
        let raw = Price::try_from(inr(bar.open)?)?;
        let modeled_costs;
        let fill_costs = match self.spread {
            Some((model, scale)) => {
                let half_bps =
                    model.cash_half_spread_bps(key, nivra_core::time::ist_minute(at), scale);
                let bps_hundredths = (half_bps * 100.0).round().clamp(0.0, 999_999.0) as i64;
                let mut cloned = self.costs.clone();
                cloned.slippage_bps = Money::try_from(Amount::from_paise(bps_hundredths))?;
                modeled_costs = cloned;
                &modeled_costs
            }
            None => self.costs,
        };
        // Apply at least one paise adverse allowance, even on a zero-slippage
        // paper schedule. This is a precision unit, not an exchange tick.
        let price = if buy {
            Portfolio::execution_with_costs(raw, tick, true, fill_costs)?
                .amount()
                .max(raw.amount().checked_add(tick.amount())?)
        } else {
            // A costed price can round to zero. Such a fill has no valid price.
            let allowance = raw.amount().checked_sub(tick.amount())?;
            if allowance == Amount::ZERO {
                self.summary.rejected_signals += 1;
                return Ok(());
            }
            match Portfolio::execution_with_costs(raw, tick, false, fill_costs) {
                Ok(price) => price.amount().min(allowance),
                Err(_) => {
                    self.summary.rejected_signals += 1;
                    return Ok(());
                }
            }
        };
        let price = Price::try_from(price)?;
        let notional = Money::try_from(price.amount().checked_mul(Amount::from_unsigned(units))?)?;
        let day = nivra_core::time::ist_date_opt(at).ok_or("archive_bars_time_invalid")?;
        let same_day = !buy
            && self
                .held
                .get(&bar.instrument)
                .is_some_and(|position| nivra_core::time::ist_date(position.fill_bar_ms) == day);
        let cost_order = if same_day {
            CostOrder {
                side: Side::Sell,
                class: CostClass::Equity,
                intraday: notional,
                delivery: Money::ZERO,
            }
        } else {
            CostOrder::delivery(side, CostClass::Equity, notional)
        };
        let fee_paise = self.costs.settle(cost_order)?;
        let fee = Money::try_from(Amount::from_paise(fee_paise))?;
        if buy {
            let paid = notional.amount().checked_add(fee.amount())?;
            if paid > self.cash {
                self.summary.rejected_signals += 1;
                return Ok(());
            }
            self.cash = self.cash.checked_sub(paid)?;
            let entry_paise =
                i64::try_from(price.amount().checked_floor_ratio(Amount::from_paise(1))?)?;
            self.held.insert(
                bar.instrument,
                Position {
                    key: key.to_owned(),
                    units,
                    paid,
                    mark: bar.close,
                    entry_paise,
                    fill_bar_ms: at,
                },
            );
        } else {
            let proceeds = notional.amount().checked_sub(fee.amount())?;
            let (credit, holdback) =
                if same_day || self.sale_credit_bps >= 10_000 || proceeds <= Amount::ZERO {
                    (proceeds, Amount::ZERO)
                } else {
                    let proceeds_paise =
                        i64::try_from(proceeds.checked_floor_ratio(Amount::from_paise(1))?)?;
                    let credit_paise =
                        (proceeds_paise.saturating_mul(i64::from(self.sale_credit_bps))) / 10_000;
                    let credit = Amount::from_paise(credit_paise);
                    (credit, proceeds.checked_sub(credit)?)
                };
            if self.cash.checked_add(credit)? < Amount::ZERO {
                self.summary.rejected_signals += 1;
                return Ok(());
            }
            let position = self
                .held
                .remove(&bar.instrument)
                .ok_or("archive_bars_position_missing")?;
            self.cash = self.cash.checked_add(credit)?;
            if holdback > Amount::ZERO {
                self.unsettled_proceeds = self.unsettled_proceeds.checked_add(holdback)?;
                self.unsettled_day = Some(day);
            }
            self.summary.closed_trades += 1;
            self.total_closed_trades += 1;
            self.summary.realized_net_pnl = self
                .summary
                .realized_net_pnl
                .checked_add(proceeds.checked_sub(position.paid)?)?;
        }
        self.trace.traded_notional = self.trace.traded_notional.checked_add(notional.amount())?;
        let day = nivra_core::time::ist_date(at);
        if self.last_fill_day.replace(day) != Some(day) {
            self.summary.active_sessions += 1;
        }
        self.summary.fills += 1;
        self.total_fills += 1;
        self.summary.fees = self.summary.fees.checked_add(fee.amount())?;
        if self.summary.fill_sample.len() < 8 {
            self.summary.fill_sample.push(Fill {
                key: key.to_owned(),
                signal_bar_ms: order.at,
                fill_bar_ms: at,
                side,
                units,
                open_paise: bar.open,
                price,
                fee,
            });
        }
        Ok(())
    }

    /// The trusted book the strategy sizes against. Every holding names the
    /// fill that opened it; a refused buy never appears here.
    pub(super) fn execution(&self, reset: bool) -> Result<BarExecution> {
        Ok(BarExecution {
            reset,
            cash_paise: i64::try_from(self.cash.checked_floor_ratio(Amount::from_paise(1))?)
                .map_err(|_| "archive_bars_cash_out_of_range")?,
            positions: self
                .held
                .iter()
                .map(|(instrument, position)| BarPosition {
                    id: instrument_id(*instrument),
                    units: position.units,
                    entry_paise: position.entry_paise,
                })
                .collect(),
        })
    }

    pub(super) fn pending_targets(&self) -> Vec<(usize, u64)> {
        self.pending
            .iter()
            .map(|(&instrument, pending)| (instrument, pending.units))
            .collect()
    }

    /// Settled cash and unsettled sale proceeds.
    pub(super) fn cash(&self) -> (Amount, Amount) {
        (self.cash, self.unsettled_proceeds)
    }

    pub(super) fn held_units(&self) -> BTreeMap<String, u64> {
        self.held
            .values()
            .map(|position| (position.key.clone(), position.units))
            .collect()
    }

    pub(super) fn on_open(&mut self, at: i64, keys: &[String], bars: &[Bar]) -> Result<()> {
        if bars.iter().any(|bar| {
            [bar.open, bar.high, bar.low, bar.close]
                .iter()
                .any(|price| *price <= 0)
        }) {
            return Err(market_archive::ZERO_PRICE_BAR.into());
        }
        let day = nivra_core::time::ist_date_opt(at).ok_or("archive_bars_time_invalid")?;
        self.settle_if_due(day)?;
        if self.summary.batches == 0 {
            self.summary.first_bar_ms = at;
        }
        self.summary.batches += 1;
        self.summary.bars += bars.len();
        self.summary.last_bar_ms = at;
        // Execute pending sells before pending buys so freed sale credit funds
        // same-session purchases regardless of instrument key order.
        if !self.pending.is_empty() {
            let mut pending_buys = Vec::new();
            for bar in bars {
                if let Some(order) = self.pending.remove(&bar.instrument) {
                    if order.units == 0 {
                        self.fill(&keys[bar.instrument], bar, at, order)?;
                    } else {
                        pending_buys.push((bar, order));
                    }
                }
            }
            for (bar, order) in pending_buys {
                self.fill(&keys[bar.instrument], bar, at, order)?;
            }
        }
        if !self.held.is_empty() {
            for bar in bars {
                if let Some(position) = self.held.get_mut(&bar.instrument) {
                    position.mark = bar.close;
                }
            }
        }
        let equity = self.equity()?;
        let bps = |amount: Amount| -> Result<i64> {
            let value = amount
                .checked_mul(Amount::from_integer(10_000))?
                .checked_floor_ratio(self.capital)?;
            Ok(i64::try_from(value).unwrap_or(i64::MAX))
        };
        self.peak_equity = self.peak_equity.max(equity);
        self.summary.max_drawdown_bps =
            self.summary
                .max_drawdown_bps
                .max(bps(self.peak_equity.checked_sub(equity)?)?);
        let total_cash = self.cash.checked_add(self.unsettled_proceeds)?;
        self.summary.peak_exposure_bps = self
            .summary
            .peak_exposure_bps
            .max(bps(equity.checked_sub(total_cash)?)?);
        match self.trace.daily_equity.last_mut() {
            Some((last, value)) if *last == day => *value = equity,
            _ => self.trace.daily_equity.push((day, equity)),
        }
        Ok(())
    }

    pub(super) fn orders(
        &mut self,
        at: i64,
        bars: &[Bar],
        mut actions: Vec<(usize, u64)>,
    ) -> Result<()> {
        actions.sort_unstable_by_key(|order| order.0);
        if actions.len() > bars.len() || actions.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            return Err("archive_bars_actions_invalid".into());
        }
        for (row, units) in actions {
            let bar = bars.get(row).ok_or("archive_bars_actions_invalid")?;
            if units > 1_000_000 {
                return Err("archive_bars_actions_invalid".into());
            }
            self.pending.insert(bar.instrument, Pending { at, units });
            self.summary.signals += 1;
        }
        Ok(())
    }

    /// Continue the book in a new reporting interval without resetting cash,
    /// holdings or pending orders. The prior interval ends where this one
    /// starts, so its P&L is the equity change over its own dates.
    pub(super) fn carry(&mut self) -> Result<Book<'a>> {
        let opening_equity = self.equity()?;
        let mut next =
            Book::new_with_policy(self.capital, self.costs, self.spread, self.sale_credit_bps);
        next.opening_equity = opening_equity;
        next.cash = self.cash;
        next.unsettled_proceeds = self.unsettled_proceeds;
        next.unsettled_day = self.unsettled_day;
        next.peak_equity = self.peak_equity;
        next.pending = self.pending.clone();
        next.held = self
            .held
            .iter()
            .map(|(instrument, position)| (*instrument, position.clone()))
            .collect();
        next.total_fills = self.total_fills;
        next.total_closed_trades = self.total_closed_trades;
        Ok(next)
    }

    pub(super) fn finish(mut self) -> Result<(Summary, Trace)> {
        self.summary.unfilled_signals = self.pending.len();
        self.summary.open_positions = self.held.len();
        self.summary.holdings_total = self.held.len();
        self.summary.holdings = self
            .held
            .values()
            .take(32)
            .map(|position| Holding {
                key: position.key.clone(),
                units: position.units,
                entry_paise: position.entry_paise,
                mark_paise: position.mark,
                fill_bar_ms: position.fill_bar_ms,
            })
            .collect();
        let round_trip_fills = self.total_closed_trades.saturating_mul(2);
        let open_position_fills = self.held.len();
        self.summary.reconciliation = Reconciliation {
            book_fills: self.total_fills,
            book_round_trip_fills: round_trip_fills,
            open_position_fills,
            unmatched_fills: self.total_fills as i64
                - round_trip_fills as i64
                - open_position_fills as i64,
        };
        self.summary.mark_to_market_pnl = self.equity()?.checked_sub(self.opening_equity)?;
        let mut previous = self.opening_equity;
        for &(day, equity) in &self.trace.daily_equity {
            self.summary
                .daily_net_pnl
                .push((day, equity.checked_sub(previous)?));
            previous = equity;
        }
        // A bar book has no executable exit at the last observed close. Value
        // the remaining holdings there, keep the open count in the report and
        // score the marked change, as the design's terminal policy allows.
        self.summary.qualification_net_pnl = Some(self.summary.mark_to_market_pnl);
        self.summary
            .daily_equity
            .clone_from(&self.trace.daily_equity);
        self.summary.traded_notional = self.trace.traded_notional;
        Ok((self.summary, self.trace))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_open_terminal_position_is_marked_at_its_last_close() -> Result<()> {
        let costs = serde_json::from_value(
            json!({"brokerage_per_order": "2", "brokerage_bps": "0", "exchange_bps": "0", "sebi_bps": "0", "stamp_duty_buy_bps": "0", "gst_bps": "0", "dp_charge_per_sell": "0", "stt": {"equity": {"delivery_buy_bps": "0", "delivery_sell_bps": "0", "intraday_sell_bps": "0"}}, "stt_rounding": "exact", "slippage_bps": "0", "rounding_increment": "0.01"}),
        )?;
        let mut book = Book::new(Amount::from_integer(5000), &costs);
        let keys = ["NSE_EQ|fixture".to_owned()];
        let bar = Bar {
            instrument: 0,
            open: 10_000,
            high: 30_000,
            low: 10_000,
            close: 29_000,
            volume: 100,
        };
        book.on_open(1, &keys, &[bar])?;
        assert_eq!(book.execution(true)?.positions, []);
        book.orders(1, &[bar], vec![(0, 1)])?;
        book.on_open(2, &keys, &[bar])?;
        let held = BarPosition {
            id: 1,
            units: 1,
            entry_paise: 10_001,
        };
        let execution = book.execution(false)?;
        assert_eq!(execution.positions, [held]);
        assert_eq!(execution.cash_paise, 489_799);
        let (summary, _) = book.finish()?;
        assert!(summary.mark_to_market_pnl > Amount::ZERO);
        assert!(summary.realized_net_pnl < Amount::ZERO || summary.open_positions > 0);
        assert_eq!(summary.open_positions, 1);
        assert_eq!(summary.holdings_total, 1);
        assert_eq!(summary.holdings[0].fill_bar_ms, 2);
        assert_eq!(summary.holdings[0].mark_paise, 29_000);
        assert_eq!(summary.reconciliation.unmatched_fills, 0);
        assert_eq!(
            summary.qualification_net_pnl,
            Some(summary.mark_to_market_pnl)
        );

        // A fold boundary continues the same book: the prior interval reports
        // its ending holding, and the carried book starts with it instead of
        // a fresh portfolio.
        let mut continued = Book::new(Amount::from_integer(5000), &costs);
        continued.on_open(1, &keys, &[bar])?;
        continued.orders(1, &[bar], vec![(0, 1)])?;
        continued.on_open(2, &keys, &[bar])?;
        let mut carried = continued.carry()?;
        let (first, _) = continued.finish()?;
        assert_eq!(first.open_positions, 1);
        assert_eq!(first.holdings_total, 1);
        assert_eq!(carried.execution(false)?.positions, [held]);
        let mut next_bar = bar;
        next_bar.close = 30_000;
        carried.on_open(3, &keys, &[next_bar])?;
        let (second, _) = carried.finish()?;
        assert_eq!(second.fills, 0);
        assert_eq!(second.open_positions, 1);
        assert!(second.mark_to_market_pnl > Amount::ZERO);
        assert_eq!(second.reconciliation.book_fills, 1);
        assert_eq!(second.reconciliation.unmatched_fills, 0);
        Ok(())
    }

    #[test]
    fn bar_signal_fills_only_at_next_open_and_pays_both_legs() -> Result<()> {
        let costs = serde_json::from_value(
            json!({"brokerage_per_order": "2", "brokerage_bps": "0", "exchange_bps": "0", "sebi_bps": "0", "stamp_duty_buy_bps": "0", "gst_bps": "0", "dp_charge_per_sell": "0", "stt": {"equity": {"delivery_buy_bps": "0", "delivery_sell_bps": "0", "intraday_sell_bps": "0"}}, "stt_rounding": "exact", "slippage_bps": "100", "rounding_increment": "0.01"}),
        )?;
        let mut book = Book::new(Amount::from_integer(5000), &costs);
        let keys = ["NSE_EQ|fixture".to_owned()];
        let mut bar = Bar {
            instrument: 0,
            open: 9_000,
            high: 19_000,
            low: 8_000,
            close: 18_000,
            volume: 100,
        };
        book.on_open(1, &keys, &[bar])?;
        book.orders(1, &[bar], vec![(0, 1)])?;
        assert_eq!(book.summary.fills, 0);
        bar.open = 10_000;
        book.on_open(2, &keys, &[bar])?;
        book.orders(2, &[bar], vec![(0, 0)])?;
        bar.open = 12_000;
        book.on_open(3, &keys, &[bar])?;
        book.orders(3, &[bar], vec![(0, 1)])?;
        let (summary, trace) = book.finish()?;
        assert_eq!(trace.traded_notional, Amount::parse("219.8")?);
        assert_eq!(summary.unfilled_signals, 1);
        assert_eq!(summary.closed_trades, 1);
        assert_eq!(summary.fees, Amount::from_integer(4));
        assert_eq!(summary.realized_net_pnl, Amount::parse("13.8")?);
        // One IST date: its net change is the whole book's change.
        let net: Amount = summary
            .daily_net_pnl
            .iter()
            .try_fold(Amount::ZERO, |sum, (_, pnl)| sum.checked_add(*pnl))?;
        assert_eq!(net, summary.mark_to_market_pnl);
        assert_eq!(summary.daily_net_pnl.len(), 1);
        assert_eq!(
            summary.fill_sample[0].price.amount(),
            Amount::from_integer(101)
        );
        assert_eq!(
            summary.fill_sample[1].price.amount(),
            Amount::parse("118.8")?
        );

        // A buy the book cannot afford never becomes a holding or a mark.
        let mut refused = Book::new(Amount::from_paise(5_000), &costs);
        refused.on_open(1, &keys, &[bar])?;
        refused.orders(1, &[bar], vec![(0, 1)])?;
        refused.on_open(2, &keys, &[bar])?;
        let (refused, _) = refused.finish()?;
        assert_eq!(refused.rejected_signals, 1);
        assert_eq!(refused.fills, 0);
        assert_eq!(refused.holdings_total, 0);
        assert_eq!(refused.mark_to_market_pnl, Amount::ZERO);

        // A sell of a position that never filled is refused, not invented.
        let mut phantom = Book::new(Amount::from_paise(50_000), &costs);
        phantom.on_open(1, &keys, &[bar])?;
        phantom.orders(1, &[bar], vec![(0, 0)])?;
        phantom.on_open(2, &keys, &[bar])?;
        let (phantom, _) = phantom.finish()?;
        assert_eq!(phantom.rejected_signals, 1);
        assert_eq!(phantom.fills, 0);
        assert_eq!(phantom.holdings_total, 0);

        // A zero-price row cannot fill or mark even if it reaches the book.
        let zero = Bar {
            instrument: 0,
            open: 0,
            high: 0,
            low: 0,
            close: 0,
            volume: 1,
        };
        let mut guarded = Book::new(Amount::from_paise(50_000), &costs);
        let error = guarded
            .fill("NSE_EQ|fixture", &zero, 2, Pending { at: 1, units: 1 })
            .unwrap_err();
        assert_eq!(error.to_string(), market_archive::ZERO_PRICE_BAR);
        assert!(guarded.held.is_empty());
        let error = guarded
            .on_open(2, &keys, &[zero])
            .expect_err("a zero bar cannot be a mark");
        assert_eq!(error.to_string(), market_archive::ZERO_PRICE_BAR);
        assert!(guarded.held.is_empty());

        // Same-day IST sell pays intraday STT without DP charge; next-day sell
        // pays delivery STT plus DP charge.
        let indian: CostStack = serde_json::from_value(json!({
            "brokerage_per_order": "0",
            "brokerage_bps": "0",
            "exchange_bps": "0",
            "sebi_bps": "0",
            "stamp_duty_buy_bps": "0",
            "gst_bps": "0",
            "dp_charge_per_sell": "15.93",
            "stt": {"equity": {"delivery_buy_bps": "10", "delivery_sell_bps": "10", "intraday_sell_bps": "2.5"}},
            "stt_rounding": "exact",
            "slippage_bps": "0",
            "rounding_increment": "0.01"
        }))?;
        let day1_open =
            chrono::DateTime::parse_from_rfc3339("2026-12-10T09:16:00+05:30")?.timestamp_millis();
        let day1_mid =
            chrono::DateTime::parse_from_rfc3339("2026-12-10T10:00:00+05:30")?.timestamp_millis();
        let day1_close =
            chrono::DateTime::parse_from_rfc3339("2026-12-10T15:00:00+05:30")?.timestamp_millis();
        let day2_open =
            chrono::DateTime::parse_from_rfc3339("2026-12-11T09:16:00+05:30")?.timestamp_millis();
        let flat_bar = Bar {
            instrument: 0,
            open: 10_000,
            high: 10_000,
            low: 10_000,
            close: 10_000,
            volume: 1000,
        };
        let mut intraday_book = Book::new(Amount::from_integer(20_000), &indian);
        intraday_book.on_open(day1_open, &keys, &[flat_bar])?;
        intraday_book.orders(day1_open, &[flat_bar], vec![(0, 100)])?;
        intraday_book.on_open(day1_mid, &keys, &[flat_bar])?;
        intraday_book.orders(day1_mid, &[flat_bar], vec![(0, 0)])?;
        intraday_book.on_open(day1_close, &keys, &[flat_bar])?;
        let (intra, _) = intraday_book.finish()?;
        // Buy ~₹10,001 pays 10 bps (~₹10.01); intraday sell ~₹9,999 pays 2.5 bps (~₹2.50), NO ₹15.93 DP charge.
        assert!(
            intra.fees < Amount::from_integer(15),
            "intraday fees={}",
            intra.fees
        );

        let mut delivery_book = Book::new(Amount::from_integer(20_000), &indian);
        delivery_book.on_open(day1_open, &keys, &[flat_bar])?;
        delivery_book.orders(day1_open, &[flat_bar], vec![(0, 100)])?;
        delivery_book.on_open(day1_mid, &keys, &[flat_bar])?;
        delivery_book.orders(day1_mid, &[flat_bar], vec![(0, 0)])?;
        delivery_book.on_open(day2_open, &keys, &[flat_bar])?;
        let (deliv, _) = delivery_book.finish()?;
        // Next-day delivery sell adds ₹15.93 DP + 10 bps STT (~₹35.93 total).
        assert!(
            deliv.fees > Amount::from_integer(30),
            "delivery fees={}",
            deliv.fees
        );

        // Sells execute before buys regardless of instrument order, delivery
        // sells credit 80% spendable on the same session while keeping NAV
        // unbroken, and the 20% holdback settles on the next session date.
        let day3_open =
            chrono::DateTime::parse_from_rfc3339("2026-12-12T09:16:00+05:30")?.timestamp_millis();
        let zero_costs: CostStack = serde_json::from_value(json!({
            "brokerage_per_order": "0",
            "brokerage_bps": "0",
            "exchange_bps": "0",
            "sebi_bps": "0",
            "stamp_duty_buy_bps": "0",
            "gst_bps": "0",
            "dp_charge_per_sell": "0",
            "stt": {"equity": {"delivery_buy_bps": "0", "delivery_sell_bps": "0", "intraday_sell_bps": "0"}},
            "stt_rounding": "exact",
            "slippage_bps": "0",
            "rounding_increment": "0.01"
        }))?;
        let pair_keys = ["NSE_EQ|AAA".to_owned(), "NSE_EQ|ZZZ".to_owned()];
        let bar_a = Bar {
            instrument: 0,
            open: 10_000,
            high: 10_000,
            low: 10_000,
            close: 10_000,
            volume: 1000,
        };
        let bar_z = Bar {
            instrument: 1,
            open: 10_000,
            high: 10_000,
            low: 10_000,
            close: 10_000,
            volume: 1000,
        };
        let mut cnc = Book::new(Amount::from_integer(10_000), &zero_costs);
        // Day 1: spend ~₹10,000 buying instrument 1 (ZZZ, 99 units @ ₹100.01 = ₹9,900.99; cash left = ₹99.01).
        cnc.on_open(day1_open, &pair_keys, &[bar_a, bar_z])?;
        cnc.orders(day1_open, &[bar_a, bar_z], vec![(1, 99)])?;
        cnc.on_open(day1_mid, &pair_keys, &[bar_a, bar_z])?;
        assert!(cnc.held.contains_key(&1));
        // Day 2: order buy on instrument 0 (AAA, 70 units ~₹7,000.70) AND sell on instrument 1 (ZZZ).
        // AAA sorts BEFORE ZZZ, so this buy ONLY fills if sells execute before buys.
        // 80% of ZZZ sale (~₹7,919.20) + ₹99.01 = ~₹8,018.21 >= ₹7,000.70, while 90 units (~₹9,000.90) would fail.
        cnc.orders(day1_mid, &[bar_a, bar_z], vec![(0, 70), (1, 0)])?;
        cnc.on_open(day2_open, &pair_keys, &[bar_a, bar_z])?;
        assert!(
            cnc.held.contains_key(&0) && !cnc.held.contains_key(&1),
            "sells must run before buys so freed 80% credit funds AAA"
        );
        assert!(
            cnc.unsettled_proceeds > Amount::from_integer(1900),
            "20% holdback must remain unsettled on day 2: {}",
            cnc.unsettled_proceeds
        );
        // NAV/equity includes unsettled proceeds so drawdown never spikes by 20%.
        assert!(
            cnc.summary.max_drawdown_bps < 50,
            "unsettled proceeds must not create fake drawdown: {} bps",
            cnc.summary.max_drawdown_bps
        );
        let cash_day2 = cnc.cash;
        // Day 3: holdback settles into spendable cash.
        cnc.on_open(day3_open, &pair_keys, &[bar_a, bar_z])?;
        assert_eq!(cnc.unsettled_proceeds, Amount::ZERO);
        assert!(cnc.cash > cash_day2.checked_add(Amount::from_integer(1900))?);
        Ok(())
    }
}
