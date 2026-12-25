//! What one strategy call sees: the near-the-money chain of executable
//! recorded quotes, the held lots, the sleeve and its costs. Then the
//! actions it returned, each refused or filled as the paper book would.
use super::{Result, Run, bump, ceil_paise, paise, units};
use crate::option_backtest::{STRIKES_NEAR, exit_paise};
use nivra_core::{
    book::SleeveId,
    execution::Instrument,
    finance::{Amount, CostClass, CostKind, Money, Price},
    market::InstrumentKind,
    quant::OptionKind,
};
use nivra_luau::luau::action::{
    ActionBook, ActionChainRow, ActionCosts, ActionHeld, ActionInstrument, ActionObservation,
    ActionOptionView, ActionQuote, ActionSizing,
};

impl Run<'_> {
    /// Call the strategy on the chain as it stands at `at`.
    pub(super) fn observe(&mut self, at: i64, clock: u32) -> Result<()> {
        let policy = self.policy();
        let (Some(spot), false) = (&self.spot, self.spot_bars.is_empty()) else {
            return Ok(());
        };
        let spot_paise = paise(spot.price)?;
        let atm = self
            .strikes
            .iter()
            .enumerate()
            .min_by_key(|(_, strike)| paise(**strike).map_or(i64::MAX, |s| (s - spot_paise).abs()))
            .map_or(0, |(index, _)| index);
        let costs = &policy.fees;
        let kind = CostKind::delivery(CostClass::Option);
        let mut quotes = Vec::new();
        let mut rows = Vec::new();
        let mut instruments = Vec::new();
        let mut shown = Vec::new();
        for (key, contract) in &self.contracts {
            let key = key.as_str();
            let offset =
                self.strikes.binary_search(&contract.strike).unwrap_or(atm) as i64 - atm as i64;
            let near = offset.unsigned_abs() <= STRIKES_NEAR as u64;
            if !near && !self.held.contains_key(key) {
                continue;
            }
            let Some(q) = self.executable(key, at).filter(|q| q.bid < q.ask) else {
                continue;
            };
            let (bid, ask) = (paise(q.bid)?, paise(q.ask)?);
            quotes.push((
                key,
                ActionQuote {
                    bid_paise: Some(bid),
                    ask_paise: Some(ask),
                    last_paise: None,
                    bid_units: q.bid_units,
                    ask_units: q.ask_units,
                    at_ms: q.receipt,
                },
            ));
            instruments.push(ActionInstrument {
                key,
                tick_paise: paise(contract.tick)?,
                lot_size: contract.lot_size,
            });
            shown.push(Instrument {
                key: key.to_owned(),
                symbol: contract.symbol.clone(),
                series: "FO".into(),
                tick: contract.tick,
                etf: false,
            });
            if !near {
                continue;
            }
            let lot = units(contract.lot_size);
            let turnover = Money::try_from(q.ask.amount().checked_mul(lot)?)?;
            let lot_cash = costs.cash_requirement(turnover, kind, false, 0)?;
            let round_trip = costs.cash_requirement(turnover, kind, true, 2)?;
            let turnover_value = turnover.amount().to_f64();
            let fee_bps = (round_trip.amount().to_f64() - turnover_value) / turnover_value * 1e4;
            let mid = (bid + ask) as f64 / 2.0;
            rows.push(ActionChainRow {
                instrument_key: key,
                option: match contract.option {
                    InstrumentKind::Call => OptionKind::Call,
                    _ => OptionKind::Put,
                },
                strike_paise: paise(contract.strike)?,
                offset,
                lot_size: contract.lot_size,
                bid_paise: bid,
                ask_paise: ask,
                spread_ticks: ((ask - bid) / paise(contract.tick)?.max(1)) as u64,
                depth_lots: q.bid_units.min(q.ask_units) / contract.lot_size.max(1),
                quote_age_ms: at.saturating_sub(q.receipt),
                open_interest: self.open_interest.get(key).copied(),
                lot_cash_paise: ceil_paise(lot_cash.amount())?,
                affordable_lots: costs.affordable_cash_lots(
                    Price::try_from(turnover.amount())?,
                    self.cash,
                    i64::MAX,
                    kind,
                    false,
                    0,
                )?,
                round_trip_cost_bps: ((fee_bps + (ask - bid) as f64 / mid * 1e4) * 100.0).round()
                    / 100.0,
            });
        }
        rows.sort_by_key(|row| (row.offset, matches!(row.option, OptionKind::Put)));
        self.out.observations += 1;
        let equity = self.equity()?.observed();
        let opening = policy.opening;
        let drawdown_bps = if equity < opening {
            u64::try_from(
                opening
                    .checked_sub(equity)?
                    .checked_mul(Amount::from_integer(10_000))?
                    .checked_floor_ratio(opening)?,
            )?
        } else {
            0
        };
        let floor = |amount: Amount| -> Result<i64> {
            Ok(i64::try_from(
                amount.checked_floor_ratio(Amount::from_paise(1))?,
            )?)
        };
        let positions = self
            .held
            .iter()
            .map(|(key, held)| {
                Ok((
                    key.as_str(),
                    ActionHeld {
                        units: held.units,
                        entry_paise: held.entry_paise,
                        mark_paise: paise(held.mark)?,
                        marked_at_ms: held.marked_at,
                        exit_intent: exit_paise(&held.exit)?,
                    },
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let sizing = &policy.sizing;
        let bps = |rate: Money| rate.amount().to_f64();
        let underlying_key = spot.key.as_str();
        let regime_rows: Vec<nivra_core::quant::OptionRegimeRow> = rows
            .iter()
            .map(|r| nivra_core::quant::OptionRegimeRow {
                option: r.option,
                strike_paise: r.strike_paise,
                offset: r.offset,
                bid_paise: r.bid_paise,
                ask_paise: r.ask_paise,
                depth_lots: r.depth_lots,
                open_interest: r.open_interest,
            })
            .collect();
        let regime = nivra_core::quant::compute_option_chain_regime(
            spot_paise,
            self.days_to_expiry,
            self.spot_bars.first().map(|b| b.open_paise),
            nivra_core::quant::PriorSpotContext::default(),
            &regime_rows,
        );
        let obs = ActionObservation {
            at_ms: at,
            prospects: Vec::new(),
            quotes,
            positions,
            instruments,
            book: ActionBook {
                sleeve: SleeveId::Options,
                equity_paise: floor(equity)?,
                cash_paise: floor(self.cash)?,
                open_positions: self.held.len() as u64,
                max_positions: sizing.max_positions.into(),
                realised_today_paise: floor(self.realised_today)?,
                drawdown_bps,
            },
            options: Some(ActionOptionView {
                underlying_key,
                spot_paise,
                spot_age_ms: at.saturating_sub(spot.receipt_ms),
                expiry: std::borrow::Cow::Owned(self.expiry.to_string()),
                days_to_expiry: self.days_to_expiry,
                expiry_day: self.days_to_expiry == 0,
                atm_strike_paise: paise(self.strikes[atm])?,
                open_minute: i64::from(policy.session_start_minute),
                entries_today: self.entries_today,
                last_exit_at_ms: self.last_exit_at_ms,
                regime,
                spot_bars: std::borrow::Cow::Borrowed(&self.spot_bars),
                rows,
            }),
            sizing: ActionSizing {
                risk_per_trade_bps: sizing.risk_per_trade_bps.into(),
                max_position_bps: sizing.max_position_bps.into(),
                max_positions: sizing.max_positions.into(),
            },
            costs: ActionCosts {
                slippage_bps: bps(costs.slippage_bps),
                brokerage_bps: bps(costs.brokerage_bps),
                exchange_bps: bps(costs.exchange_bps),
                sebi_bps: bps(costs.sebi_bps),
                stamp_duty_buy_bps: bps(costs.stamp_duty_buy_bps),
                gst_bps: bps(costs.gst_bps),
                buy_bps: 0.0,
                sell_bps: 0.0,
            },
        };
        let actions = match self.script.call(&obs) {
            Ok(actions) => actions,
            Err(error) => {
                bump(&mut self.out.failures, error.code.as_str());
                return Ok(());
            }
        };
        self.act(actions, &shown, at, clock)
    }
}
