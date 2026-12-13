use super::*;
use nivra_core::{
    market::MAX_FINANCIAL_AGE_MS,
    strategy::{Feature, indexed_features, median_move, screening_move},
};
use nivra_luau::luau::action::{
    ActionBook, ActionCosts, ActionHeld, ActionInstrument, ActionObservation, ActionProspect,
    ActionQuote, ActionSizing,
};

fn paise(value: Amount) -> Result<i64> {
    Ok(i64::try_from(
        value.checked_floor_ratio(Amount::from_paise(1))?,
    )?)
}

impl Lane {
    pub(super) fn observe(
        &mut self,
        r: &Request,
        at: i64,
        rows: &[Row<'_>],
        quotes: &Quotes,
    ) -> Result<()> {
        for (key, q) in quotes {
            self.scanner
                .observe_price(at, key, q.bid, at, at, MAX_FINANCIAL_AGE_MS, None)?;
        }
        let median = median_move(
            self.scanner
                .samples
                .values()
                .filter_map(|s| screening_move(s, at)),
        );
        let keys = rows
            .iter()
            .map(|(i, _, _)| &i.key)
            .filter(|k| quotes.contains_key(*k) && !self.book.positions.contains_key(*k));
        let features = indexed_features(&self.scanner, keys, at, median);
        let prospects = features
            .iter()
            .enumerate()
            .map(|(n, row)| ActionProspect {
                key: &row.key,
                rank: n as u64 + 1,
                score: row
                    .features
                    .get(&Feature::AbsoluteMoveBps)
                    .copied()
                    .unwrap_or_default(),
                features: row.features.iter().map(|(f, v)| (f.as_str(), *v)).collect(),
            })
            .collect();
        let instruments: Vec<_> = quotes
            .keys()
            .chain(
                self.book
                    .positions
                    .keys()
                    .filter(|k| !quotes.contains_key(*k)),
            )
            .map(|key| r.instruments[key].clone())
            .collect();
        let equity = self.book.equity()?;
        let capital = self.book.allocation()?;
        let realised = self
            .book
            .realised_net_pnl()
            .into_iter()
            .flatten()
            .try_fold(Amount::ZERO, |sum, p| sum.checked_add(p))?;
        let bps = |m: Money| m.amount().to_f64();
        let fees = &r.fees;
        let obs = ActionObservation {
            at_ms: at,
            prospects,
            options: None,
            instruments: instruments
                .iter()
                .map(|i| {
                    Ok(ActionInstrument {
                        key: &i.key,
                        tick_paise: paise(i.tick.amount())?,
                        lot_size: 1,
                    })
                })
                .collect::<Result<_>>()?,
            quotes: quotes
                .iter()
                .map(|(key, q)| {
                    Ok((
                        key.as_str(),
                        ActionQuote {
                            bid_paise: Some(paise(q.bid.amount())?),
                            ask_paise: Some(paise(q.ask.amount())?),
                            bid_units: q.bid_units,
                            ask_units: q.ask_units,
                            last_paise: None,
                            at_ms: q.receipt,
                        },
                    ))
                })
                .collect::<Result<_>>()?,
            positions: self
                .book
                .positions
                .iter()
                .map(|(key, p)| {
                    Ok((
                        key.as_str(),
                        ActionHeld {
                            units: p.units,
                            entry_paise: paise(p.entry.amount())?,
                            mark_paise: paise(p.mark.amount())?,
                            marked_at_ms: p.marked_at,
                            exit_intent: p
                                .exit_intent
                                .as_ref()
                                .map(crate::option_backtest::exit_paise)
                                .transpose()?
                                .unwrap_or_default(),
                        },
                    ))
                })
                .collect::<Result<_>>()?,
            book: ActionBook {
                sleeve: SLEEVE,
                equity_paise: paise(equity)?,
                cash_paise: paise(self.book.sleeve_spendable_cash(SLEEVE, at)?)?,
                open_positions: self.book.positions.len() as u64,
                max_positions: r.sizing.max_positions.into(),
                realised_today_paise: paise(realised)?,
                drawdown_bps: u64::try_from(
                    capital
                        .checked_sub(equity)?
                        .max(Amount::ZERO)
                        .checked_mul(Amount::from_integer(10_000))?
                        .checked_floor_ratio(capital)?,
                )?,
            },
            sizing: ActionSizing {
                risk_per_trade_bps: r.sizing.risk_per_trade_bps.into(),
                max_position_bps: r.sizing.max_position_bps.into(),
                max_positions: r.sizing.max_positions.into(),
            },
            costs: ActionCosts {
                slippage_bps: bps(fees.slippage_bps),
                brokerage_bps: bps(fees.brokerage_bps),
                exchange_bps: bps(fees.exchange_bps),
                sebi_bps: bps(fees.sebi_bps),
                stamp_duty_buy_bps: bps(fees.stamp_duty_buy_bps),
                gst_bps: bps(fees.gst_bps),
                ..Default::default()
            },
        };
        match self
            .script
            .call(&obs)
            .map_err(|_| "strategy_call_failed")
            .and_then(|outputs| planner_actions(outputs, &instruments))
        {
            Ok(actions) if !actions.is_empty() => {
                self.pending = Some(Pending {
                    due: at + i64::try_from(r.decision_latency_ms)?,
                    instruments,
                    intents: actions.into_iter().map(Intent::from).collect(),
                })
            }
            Ok(_) => (),
            Err(_) => self.failures += 1,
        }
        Ok(())
    }
}
