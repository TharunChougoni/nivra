//! The typed observation one strategy call sees, read from the book, the frozen
//! quotes and the sleeve's market.
use super::Prospect;
use crate::runtime::{Result, options::strategy_view::OptionView};
use nivra_core::{
    execution::{ExitIntent, Instrument, Portfolio, Quote},
    finance::{Amount, CostStack},
    market::Segment,
    quant::OptionKind,
    sleeve::{SizingPolicy, Sleeve},
};
use nivra_sandbox::luau::action::{
    ActionBook, ActionChainRow, ActionCosts, ActionExitIntent, ActionHeld, ActionInstrument,
    ActionObservation, ActionOptionView, ActionProspect, ActionQuote, ActionSizing, ActionSpotBar,
};
use std::collections::BTreeMap;

const DAY_MS: i64 = 86_400_000;

/// What one sleeve's strategy may buy: ranked cash prospects, or the Nifty
/// chain near the money. The sleeve decides the book, policy and segment.
#[derive(Clone, Copy)]
pub(crate) enum Market<'a> {
    Cash(&'a [Prospect]),
    Options(&'a OptionView),
}

impl Market<'_> {
    fn sleeve(self) -> Sleeve {
        match self {
            Self::Cash(_) => Sleeve::Cash,
            Self::Options(_) => Sleeve::Options,
        }
    }
}

/// How an amount with a fraction of a paisa becomes whole paise. Money a
/// strategy can spend rounds down and money it must find rounds up.
#[derive(Clone, Copy)]
enum Round {
    Down,
    Nearest,
    Up,
}

fn paise(amount: Amount, round: Round) -> Result<i64> {
    let whole = i64::try_from(amount.checked_floor_ratio(Amount::from_paise(1))?)?;
    let rest = amount.checked_sub(Amount::from_paise(whole))?;
    let half = Amount::from_paise(1).checked_div(Amount::from_integer(2))?;
    Ok(match round {
        Round::Down if rest < Amount::ZERO => whole - 1,
        Round::Up if rest > Amount::ZERO => whole + 1,
        Round::Nearest if rest >= half => whole + 1,
        Round::Nearest if rest <= Amount::ZERO.checked_sub(half)? => whole - 1,
        _ => whole,
    })
}

#[cfg(test)]
fn text_paise(text: &str, round: Round) -> Result<i64> {
    paise(Amount::parse(text)?, round)
}

fn book(
    portfolio: &Portfolio,
    sleeve: Sleeve,
    policy: &SizingPolicy,
    at_ms: i64,
) -> Result<ActionBook> {
    let equity = portfolio.sleeve_equity(sleeve)?;
    let allocated = portfolio.sleeve_allocation(sleeve)?;
    let day = |ms: i64| (ms + nivra_core::time::IST_OFFSET_MS).div_euclid(DAY_MS);
    // Net realised P&L of the sleeve's sells on the call's IST date.
    let realised_today = portfolio
        .fills
        .iter()
        .zip(portfolio.realised_net_pnl())
        .filter(|(f, _)| Sleeve::of_key(&f.instrument.key) == sleeve && day(f.at) == day(at_ms))
        .filter_map(|(_, pnl)| pnl)
        .try_fold(Amount::ZERO, |sum, pnl| sum.checked_add(pnl))?;
    // How far sleeve equity is below the sleeve's allocated capital.
    let drawdown_bps = if allocated > Amount::ZERO && equity < allocated {
        u64::try_from(
            allocated
                .checked_sub(equity)?
                .checked_mul(Amount::from_integer(10_000))?
                .checked_floor_ratio(allocated)?,
        )?
    } else {
        0
    };
    Ok(ActionBook {
        sleeve,
        equity_paise: paise(equity, Round::Down)?,
        // Spendable cash: delivered sale proceeds settle in a later session.
        cash_paise: paise(portfolio.sleeve_spendable_cash(sleeve, at_ms)?, Round::Down)?,
        open_positions: portfolio.sleeve_positions(sleeve) as u64,
        max_positions: policy.max_positions.into(),
        realised_today_paise: paise(realised_today, Round::Down)?,
        drawdown_bps,
    })
}

fn quote(quote: &Quote) -> Result<ActionQuote> {
    Ok(ActionQuote {
        bid_paise: Some(paise(quote.bid.amount(), Round::Down)?),
        ask_paise: Some(paise(quote.ask.amount(), Round::Up)?),
        // An executable quote is depth alone.
        last_paise: None,
        bid_units: quote.bid_units,
        ask_units: quote.ask_units,
        at_ms: quote.oldest_clock(),
    })
}

fn exit(exit: &ExitIntent) -> Result<ActionExitIntent> {
    let price = |price: Option<nivra_core::finance::Price>| {
        price
            .map(|price| paise(price.amount(), Round::Nearest))
            .transpose()
    };
    Ok(ActionExitIntent {
        target_paise: price(exit.target)?,
        stop_paise: price(exit.stop)?,
        time_ms: exit.time,
    })
}

fn option_view(view: &OptionView) -> Result<ActionOptionView<'_>> {
    let bar_paise = |rupees: f64| (rupees * 100.0).round() as i64;
    let chain = &view.chain;
    Ok(ActionOptionView {
        underlying_key: &chain.underlying_key,
        spot_paise: paise(chain.spot_amount, Round::Nearest)?,
        spot_age_ms: chain.spot_age_ms,
        expiry: chain.expiry.to_string(),
        days_to_expiry: chain.days_to_expiry,
        expiry_day: chain.expiry_day,
        atm_strike_paise: paise(chain.atm_strike_amount, Round::Nearest)?,
        open_minute: view.open_minute.into(),
        entries_today: view.entries_today as u64,
        last_exit_at_ms: view.last_exit_at_ms,
        spot_bars: view
            .spot_bars
            .iter()
            .map(|bar| ActionSpotBar {
                minute: bar.minute.into(),
                open_paise: bar_paise(bar.open),
                high_paise: bar_paise(bar.high),
                low_paise: bar_paise(bar.low),
                close_paise: bar_paise(bar.close),
            })
            .collect(),
        rows: chain
            .rows
            .iter()
            .map(|row| {
                Ok(ActionChainRow {
                    instrument_key: &row.instrument_key,
                    option: if row.option == "call" {
                        OptionKind::Call
                    } else {
                        OptionKind::Put
                    },
                    strike_paise: paise(row.strike_amount, Round::Nearest)?,
                    offset: row.offset,
                    lot_size: row.lot_size,
                    bid_paise: paise(row.bid_amount, Round::Down)?,
                    ask_paise: paise(row.ask_amount, Round::Up)?,
                    spread_ticks: row.spread_ticks,
                    depth_lots: row.depth_lots,
                    quote_age_ms: row.quote_age_ms,
                    open_interest: row.open_interest,
                    lot_cash_paise: paise(row.lot_cash_amount, Round::Up)?,
                    affordable_lots: row.affordable_lots,
                    round_trip_cost_bps: row.round_trip_cost_bps,
                })
            })
            .collect::<Result<_>>()?,
    })
}

fn costs(costs: &CostStack) -> ActionCosts {
    let bps = |rate: nivra_core::finance::Money| rate.amount().to_f64();
    ActionCosts {
        slippage_bps: bps(costs.slippage_bps),
        brokerage_bps: bps(costs.brokerage_bps),
        exchange_bps: bps(costs.exchange_bps),
        sebi_bps: bps(costs.sebi_bps),
        stamp_duty_buy_bps: bps(costs.stamp_duty_buy_bps),
        gst_bps: bps(costs.gst_bps),
        // The fee schedule has no flat per-side rate.
        buy_bps: 0.0,
        sell_bps: 0.0,
    }
}

/// One call's frozen input, and the instruments its actions may name.
pub(crate) struct Observation<'a> {
    pub(crate) input: ActionObservation<'a>,
    instruments: BTreeMap<&'a str, &'a Instrument>,
}

impl<'a> Observation<'a> {
    pub(crate) fn new(
        at_ms: i64,
        market: Market<'a>,
        quotes: &'a BTreeMap<String, Quote>,
        portfolio: &'a Portfolio,
        universe: &'a BTreeMap<String, Instrument>,
        cost_stack: &CostStack,
    ) -> std::result::Result<Self, &'static str> {
        let sleeve = market.sleeve();
        let (prospects, options) = match market {
            Market::Cash(prospects) => (prospects, None),
            Market::Options(view) => (
                &[][..],
                Some(option_view(view).map_err(|_| "strategy_options_invalid")?),
            ),
        };
        // The sleeve must be funded and carry its policy; either missing ends
        // the call.
        let sizing = portfolio
            .sizing
            .as_ref()
            .ok_or("strategy_sizing_policy_missing")?
            .get(sleeve)
            .ok_or("strategy_sizing_policy_missing")?;
        let book = book(portfolio, sleeve, sizing, at_ms).map_err(|_| "strategy_book_invalid")?;
        let mut instruments: BTreeMap<&str, &Instrument> = prospects
            .iter()
            .map(|p| &p.key)
            .chain(quotes.keys())
            .filter_map(|key| universe.get(key))
            .filter(|i| Segment::from_key(&i.key) == Some(sleeve.segment()))
            .map(|i| (i.key.as_str(), i))
            .collect();
        let positions = portfolio
            .positions
            .iter()
            .filter(|(key, _)| Segment::from_key(key) == Some(sleeve.segment()))
            .map(|(key, p)| {
                instruments.insert(key.as_str(), &p.instrument);
                let held = ActionHeld {
                    units: p.units,
                    entry_paise: paise(p.entry.amount(), Round::Nearest)?,
                    mark_paise: paise(p.mark.amount(), Round::Nearest)?,
                    marked_at_ms: p.marked_at,
                    exit_intent: match &p.exit_intent {
                        Some(intent) => exit(intent)?,
                        None => ActionExitIntent::default(),
                    },
                };
                Ok((key.as_str(), held))
            })
            .collect::<Result<_>>()
            .map_err(|_| "strategy_book_invalid")?;
        let quotes = quotes
            .iter()
            .filter(|(key, _)| instruments.contains_key(key.as_str()))
            .map(|(key, q)| Ok((key.as_str(), quote(q)?)))
            .collect::<Result<_>>()
            .map_err(|_| "strategy_quote_invalid")?;
        let listed = instruments
            .values()
            .map(|i| {
                Ok(ActionInstrument {
                    key: &i.key,
                    tick_paise: i64::try_from(
                        i.tick.amount().checked_floor_ratio(Amount::from_paise(1))?,
                    )?,
                    lot_size: portfolio
                        .option_contract(&i.key)
                        .map_or(1, |contract| contract.lot_size),
                })
            })
            .collect::<Result<Vec<_>>>()
            .map_err(|_| "strategy_instrument_invalid")?;
        let exact_tick = |(listed, i): (&ActionInstrument<'_>, &&Instrument)| {
            Amount::from_paise(listed.tick_paise) == i.tick.amount()
        };
        if !listed.iter().zip(instruments.values()).all(exact_tick) {
            return Err("strategy_instrument_invalid");
        }
        Ok(Self {
            input: ActionObservation {
                at_ms,
                prospects: prospects
                    .iter()
                    .map(|p| ActionProspect {
                        key: &p.key,
                        rank: p.rank as u64,
                        score: p.score,
                        features: p.features.iter().map(|(f, v)| (f.as_str(), *v)).collect(),
                    })
                    .collect(),
                quotes,
                positions,
                instruments: listed,
                book,
                options,
                sizing: ActionSizing {
                    risk_per_trade_bps: sizing.risk_per_trade_bps.into(),
                    max_position_bps: sizing.max_position_bps.into(),
                    max_positions: sizing.max_positions.into(),
                },
                costs: costs(cost_stack),
            },
            instruments,
        })
    }

    /// The bytes a worker reads.
    pub(crate) fn frame(&self) -> Vec<u8> {
        let mut frame = Vec::new();
        self.input.encode(&mut frame);
        frame
    }

    /// The only instruments the call's actions may name.
    pub(crate) fn instruments(&self) -> Vec<Instrument> {
        self.instruments.values().copied().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fraction_of_a_paisa_never_flatters_the_strategy() {
        let whole = |text: &str| {
            [Round::Down, Round::Nearest, Round::Up].map(|round| text_paise(text, round).unwrap())
        };
        assert_eq!(whole("12.34"), [1_234; 3]);
        assert_eq!(whole("12.344"), [1_234, 1_234, 1_235]);
        assert_eq!(whole("12.345"), [1_234, 1_235, 1_235]);
        assert_eq!(whole("-12.344"), [-1_235, -1_234, -1_234]);
        assert_eq!(whole("-12.345"), [-1_235, -1_235, -1_234]);
        assert_eq!(whole("-0.001"), [-1, 0, 0]);
    }
}
