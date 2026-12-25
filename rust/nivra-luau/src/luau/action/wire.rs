//! The frames of an action worker. A worker's ready frame names the code it
//! runs, because an upgrade can replace the binary under a running controller.

use super::super::wire::{Decoded, INVALID, Reader, frame, put_error, put_len, put_text};
use super::{
    ActionBook, ActionBudget, ActionChainRow, ActionCosts, ActionExitIntent, ActionHeld,
    ActionInstrument, ActionObservation, ActionOptionView, ActionOutput, ActionProspect,
    ActionQuote, ActionReply, ActionSide, ActionSizing, ActionSpotBar, ActionWorkerInit,
    MAX_ACTIONS, MAX_RATIONALE, action_runner_sha256,
};
use crate::luau::LuauError;
use nivra_core::quant::OptionKind;
use std::time::Duration;

const MAX_KEY: usize = 256;

fn put_i64(out: &mut Vec<u8>, values: impl IntoIterator<Item = i64>) {
    for value in values {
        out.extend(value.to_le_bytes());
    }
}

fn put_u64(out: &mut Vec<u8>, values: impl IntoIterator<Item = u64>) {
    for value in values {
        out.extend(value.to_le_bytes());
    }
}

fn put_f64(out: &mut Vec<u8>, values: impl IntoIterator<Item = f64>) {
    for value in values {
        out.extend(value.to_le_bytes());
    }
}

fn put_optional(out: &mut Vec<u8>, value: Option<[u8; 8]>) {
    out.push(u8::from(value.is_some()));
    out.extend(value.into_iter().flatten());
}

fn put_exit(out: &mut Vec<u8>, exit: &ActionExitIntent) {
    for value in [exit.target_paise, exit.stop_paise, exit.time_ms] {
        put_optional(out, value.map(i64::to_le_bytes));
    }
}

fn put_list<T>(out: &mut Vec<u8>, items: &[T], mut put: impl FnMut(&mut Vec<u8>, &T)) {
    put_len(out, items.len());
    for item in items {
        put(out, item);
    }
}

impl<'a> Reader<'a> {
    fn optional<T>(&mut self, read: impl FnOnce(&mut Self) -> Decoded<T>) -> Decoded<Option<T>> {
        self.flag()?.then(|| read(self)).transpose()
    }

    /// The count says how often to read, and never how much to allocate.
    fn list<T>(&mut self, mut read: impl FnMut(&mut Self) -> Decoded<T>) -> Decoded<Vec<T>> {
        let len = self.len()?;
        let mut items = Vec::with_capacity(len.min(64));
        for _ in 0..len {
            items.push(read(self)?);
        }
        Ok(items)
    }

    fn exit(&mut self) -> Decoded<ActionExitIntent> {
        Ok(ActionExitIntent {
            target_paise: self.optional(Self::i64)?,
            stop_paise: self.optional(Self::i64)?,
            time_ms: self.optional(Self::i64)?,
        })
    }
}

impl ActionWorkerInit {
    pub fn encode(&self, out: &mut Vec<u8>) {
        frame(out, |out| {
            put_text(out, &self.source);
            put_text(out, &self.params_json);
            let budget = [self.budget.startup, self.budget.call];
            put_u64(out, budget.map(|wall| wall.as_millis() as u64));
        });
    }

    pub(super) fn decode(body: &[u8]) -> Decoded<Self> {
        let mut input = Reader(body);
        let init = Self {
            source: input.text()?.into(),
            params_json: input.text()?.into(),
            budget: ActionBudget {
                startup: Duration::from_millis(input.u64()?),
                call: Duration::from_millis(input.u64()?),
            },
        };
        input.end()?;
        Ok(init)
    }
}

impl<'a> ActionObservation<'a> {
    pub fn encode(&self, out: &mut Vec<u8>) {
        let estimated = 256
            + self.prospects.len() * 256
            + self.quotes.len() * 80
            + self.positions.len() * 96
            + self.instruments.len() * 40
            + self
                .options
                .as_ref()
                .map_or(0, |o| 128 + o.spot_bars.len() * 40 + o.rows.len() * 128);
        out.reserve(estimated);
        frame(out, |out| {
            put_i64(out, [self.at_ms]);
            put_list(out, &self.prospects, |out, p| {
                put_text(out, p.key);
                put_u64(out, [p.rank]);
                put_f64(out, [p.score]);
                put_list(out, &p.features, |out, (name, value)| {
                    put_text(out, name);
                    put_f64(out, [*value]);
                });
            });
            put_list(out, &self.quotes, |out, (key, q)| {
                put_text(out, key);
                for price in [q.bid_paise, q.ask_paise, q.last_paise] {
                    put_optional(out, price.map(i64::to_le_bytes));
                }
                put_u64(out, [q.bid_units, q.ask_units]);
                put_i64(out, [q.at_ms]);
            });
            put_list(out, &self.positions, |out, (key, held)| {
                put_text(out, key);
                put_u64(out, [held.units]);
                put_i64(out, [held.entry_paise, held.mark_paise, held.marked_at_ms]);
                put_exit(out, &held.exit_intent);
            });
            put_list(out, &self.instruments, |out, i| {
                put_text(out, i.key);
                put_i64(out, [i.tick_paise]);
                put_u64(out, [i.lot_size]);
            });
            let ActionBook {
                sleeve,
                equity_paise,
                cash_paise,
                open_positions,
                max_positions,
                realised_today_paise,
                drawdown_bps,
            } = self.book;
            put_text(out, sleeve.as_str());
            put_i64(out, [equity_paise, cash_paise, realised_today_paise]);
            put_u64(out, [open_positions, max_positions, drawdown_bps]);
            out.push(u8::from(self.options.is_some()));
            if let Some(view) = &self.options {
                view.encode(out);
            }
            let ActionSizing {
                risk_per_trade_bps,
                max_position_bps,
                max_positions,
            } = self.sizing;
            put_u64(out, [risk_per_trade_bps, max_position_bps, max_positions]);
            let costs = self.costs;
            put_f64(
                out,
                [
                    costs.slippage_bps,
                    costs.brokerage_bps,
                    costs.exchange_bps,
                    costs.sebi_bps,
                    costs.stamp_duty_buy_bps,
                    costs.gst_bps,
                    costs.buy_bps,
                    costs.sell_bps,
                ],
            );
        });
    }

    pub(super) fn decode(body: &'a [u8]) -> Decoded<Self> {
        let mut input = Reader(body);
        let observation = Self {
            at_ms: input.i64()?,
            prospects: input.list(|input| {
                Ok(ActionProspect {
                    key: input.text()?,
                    rank: input.u64()?,
                    score: input.f64()?,
                    features: input.list(|input| Ok((input.text()?, input.f64()?)))?,
                })
            })?,
            quotes: input.list(|input| {
                Ok((
                    input.text()?,
                    ActionQuote {
                        bid_paise: input.optional(Reader::i64)?,
                        ask_paise: input.optional(Reader::i64)?,
                        last_paise: input.optional(Reader::i64)?,
                        bid_units: input.u64()?,
                        ask_units: input.u64()?,
                        at_ms: input.i64()?,
                    },
                ))
            })?,
            positions: input.list(|input| {
                Ok((
                    input.text()?,
                    ActionHeld {
                        units: input.u64()?,
                        entry_paise: input.i64()?,
                        mark_paise: input.i64()?,
                        marked_at_ms: input.i64()?,
                        exit_intent: input.exit()?,
                    },
                ))
            })?,
            instruments: input.list(|input| {
                Ok(ActionInstrument {
                    key: input.text()?,
                    tick_paise: input.i64()?,
                    lot_size: input.u64()?,
                })
            })?,
            book: ActionBook {
                sleeve: input.text()?.parse().map_err(|_| INVALID)?,
                equity_paise: input.i64()?,
                cash_paise: input.i64()?,
                realised_today_paise: input.i64()?,
                open_positions: input.u64()?,
                max_positions: input.u64()?,
                drawdown_bps: input.u64()?,
            },
            options: input.optional(ActionOptionView::decode)?,
            sizing: ActionSizing {
                risk_per_trade_bps: input.u64()?,
                max_position_bps: input.u64()?,
                max_positions: input.u64()?,
            },
            costs: ActionCosts {
                slippage_bps: input.f64()?,
                brokerage_bps: input.f64()?,
                exchange_bps: input.f64()?,
                sebi_bps: input.f64()?,
                stamp_duty_buy_bps: input.f64()?,
                gst_bps: input.f64()?,
                buy_bps: input.f64()?,
                sell_bps: input.f64()?,
            },
        };
        input.end()?;
        Ok(observation)
    }
}

impl<'a> ActionOptionView<'a> {
    fn encode(&self, out: &mut Vec<u8>) {
        put_text(out, self.underlying_key);
        put_text(out, &self.expiry);
        out.push(u8::from(self.expiry_day));
        put_i64(
            out,
            [
                self.spot_paise,
                self.spot_age_ms,
                self.days_to_expiry,
                self.atm_strike_paise,
                self.open_minute,
            ],
        );
        put_u64(out, [self.entries_today]);
        put_optional(out, self.last_exit_at_ms.map(i64::to_le_bytes));
        let r = &self.regime;
        for f in [
            r.atm_iv,
            r.iv_skew,
            r.rv_20d,
            r.iv_rv_ratio,
            r.pcr_oi,
            r.pcr_depth,
            r.overnight_gap_bps,
        ] {
            put_optional(out, f.map(f64::to_le_bytes));
        }
        for i in [r.prior_close_paise, r.prior_high_paise, r.prior_low_paise] {
            put_optional(out, i.map(i64::to_le_bytes));
        }
        put_list(out, &self.spot_bars, |out, bar| {
            put_i64(
                out,
                [
                    bar.minute,
                    bar.open_paise,
                    bar.high_paise,
                    bar.low_paise,
                    bar.close_paise,
                ],
            );
        });
        put_list(out, &self.rows, |out, row| {
            put_text(out, row.instrument_key);
            out.push(u8::from(row.option == OptionKind::Put));
            put_i64(
                out,
                [
                    row.strike_paise,
                    row.offset,
                    row.bid_paise,
                    row.ask_paise,
                    row.quote_age_ms,
                    row.lot_cash_paise,
                ],
            );
            put_u64(
                out,
                [
                    row.lot_size,
                    row.spread_ticks,
                    row.depth_lots,
                    row.affordable_lots,
                ],
            );
            put_optional(out, row.open_interest.map(u64::to_le_bytes));
            put_f64(out, [row.round_trip_cost_bps]);
        });
    }

    fn decode(input: &mut Reader<'a>) -> Decoded<Self> {
        Ok(Self {
            underlying_key: input.text()?,
            expiry: std::borrow::Cow::Borrowed(input.text()?),
            expiry_day: input.flag()?,
            spot_paise: input.i64()?,
            spot_age_ms: input.i64()?,
            days_to_expiry: input.i64()?,
            atm_strike_paise: input.i64()?,
            open_minute: input.i64()?,
            entries_today: input.u64()?,
            last_exit_at_ms: input.optional(Reader::i64)?,
            regime: nivra_core::quant::OptionChainRegime {
                atm_iv: input.optional(Reader::f64)?,
                iv_skew: input.optional(Reader::f64)?,
                rv_20d: input.optional(Reader::f64)?,
                iv_rv_ratio: input.optional(Reader::f64)?,
                pcr_oi: input.optional(Reader::f64)?,
                pcr_depth: input.optional(Reader::f64)?,
                overnight_gap_bps: input.optional(Reader::f64)?,
                prior_close_paise: input.optional(Reader::i64)?,
                prior_high_paise: input.optional(Reader::i64)?,
                prior_low_paise: input.optional(Reader::i64)?,
            },
            spot_bars: std::borrow::Cow::Owned(input.list(|input| {
                Ok(ActionSpotBar {
                    minute: input.i64()?,
                    open_paise: input.i64()?,
                    high_paise: input.i64()?,
                    low_paise: input.i64()?,
                    close_paise: input.i64()?,
                })
            })?),
            rows: input.list(|input| {
                Ok(ActionChainRow {
                    instrument_key: input.text()?,
                    option: if input.flag()? {
                        OptionKind::Put
                    } else {
                        OptionKind::Call
                    },
                    strike_paise: input.i64()?,
                    offset: input.i64()?,
                    bid_paise: input.i64()?,
                    ask_paise: input.i64()?,
                    quote_age_ms: input.i64()?,
                    lot_cash_paise: input.i64()?,
                    lot_size: input.u64()?,
                    spread_ticks: input.u64()?,
                    depth_lots: input.u64()?,
                    affordable_lots: input.u64()?,
                    open_interest: input.optional(Reader::u64)?,
                    round_trip_cost_bps: input.f64()?,
                })
            })?,
        })
    }
}

pub(super) fn encode_ready(loaded: Result<(), &LuauError>, out: &mut Vec<u8>) {
    frame(out, |out| {
        out.push(u8::from(loaded.is_ok()));
        put_text(out, &action_runner_sha256());
        if let Err(error) = loaded {
            put_error(out, error);
        }
    });
}

/// Read a worker's first reply: the [`action_runner_sha256`] it runs, and
/// whether the script loaded.
pub fn decode_ready(body: &[u8]) -> Result<(String, Result<(), LuauError>), &'static str> {
    let mut input = Reader(body);
    let ok = input.flag()?;
    let runner = input.text()?.into();
    let loaded = if ok { Ok(()) } else { Err(input.error()?) };
    input.end()?;
    Ok((runner, loaded))
}

/// The longest reply body a worker may send.
pub const fn max_reply_bytes() -> usize {
    // A side, six optional values, a conviction and two text lengths.
    const FIXED: usize = 1 + 6 * 9 + 2 * 4;
    1 + 8 + 4 + MAX_ACTIONS * (FIXED + MAX_KEY + MAX_RATIONALE)
}

impl ActionReply {
    pub(super) fn encode(&self, out: &mut Vec<u8>) {
        frame(out, |out| {
            out.push(u8::from(self.outcome.is_ok()));
            put_u64(out, [self.elapsed_us]);
            match &self.outcome {
                Ok(actions) => put_list(out, actions, |out, action| {
                    put_text(out, &action.instrument_key);
                    out.push(match action.side {
                        ActionSide::Buy => 0,
                        ActionSide::Sell => 1,
                        ActionSide::ReviseExit => 2,
                    });
                    put_optional(out, action.limit_price_paise.map(i64::to_le_bytes));
                    put_optional(out, action.units.map(u64::to_le_bytes));
                    put_optional(out, action.conviction.map(f64::to_le_bytes));
                    put_text(out, &action.rationale);
                    put_exit(out, &action.exit_intent);
                }),
                Err(error) => put_error(out, error),
            }
        });
    }
}

/// Read a reply body. The worker ran untrusted code, so the caller must still
/// check each action against its observation.
pub fn decode_reply(body: &[u8]) -> Result<ActionReply, &'static str> {
    let mut input = Reader(body);
    let ok = input.flag()?;
    let elapsed_us = input.u64()?;
    let outcome = if ok {
        let actions = input.list(|input| {
            Ok(ActionOutput {
                instrument_key: input.text()?.into(),
                side: match input.array()? {
                    [0] => ActionSide::Buy,
                    [1] => ActionSide::Sell,
                    [2] => ActionSide::ReviseExit,
                    _ => return Err(INVALID),
                },
                limit_price_paise: input.optional(Reader::i64)?,
                units: input.optional(Reader::u64)?,
                conviction: input.optional(Reader::f64)?,
                rationale: input.text()?.into(),
                exit_intent: input.exit()?,
            })
        })?;
        if actions.len() > MAX_ACTIONS {
            return Err(INVALID);
        }
        Ok(actions)
    } else {
        Err(input.error()?)
    };
    input.end()?;
    Ok(ActionReply {
        elapsed_us,
        outcome,
    })
}
