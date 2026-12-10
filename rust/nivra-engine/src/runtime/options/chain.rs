//! The near-the-money Nifty option chain. Rows hold only contracts with a
//! recent two-sided depth read, and carry what a long-premium entry needs:
//! spread in ticks, depth in lots, open interest, the cash one lot needs and
//! the round-trip cost. Screening only: execution reads its own quote under
//! the 2 s bound.
use super::SpotQuote;
use crate::runtime::Result;
use chrono::NaiveDate;
use nivra_core::book::SleeveId;
use nivra_core::execution::{Portfolio, Scanner};
use nivra_core::finance::{Amount, CostClass, CostKind, Money, Price};
use nivra_core::market::{InstrumentKind, OptionCatalog};
use nivra_core::time::ExchangeDate;
use serde::Serialize;

/// A depth read older than this leaves the chain. The controller refreshes
/// option depth every 2 s, so this tolerates one late pass.
pub(crate) const SCREEN_MAX_AGE_MS: i64 = 5_000;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Chain {
    pub underlying_key: String,
    pub spot: String,
    pub spot_age_ms: i64,
    pub expiry: ExchangeDate,
    pub days_to_expiry: i64,
    pub expiry_day: bool,
    pub atm_strike: String,
    pub rows: Vec<ChainRow>,
    #[serde(skip)]
    pub spot_value: f64,
    #[serde(skip)]
    pub spot_amount: Amount,
    #[serde(skip)]
    pub atm_strike_amount: Amount,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct ChainRow {
    pub instrument_key: String,
    pub option: &'static str,
    pub strike: String,
    /// Strikes away from the at-the-money strike; negative below it.
    pub offset: i64,
    pub lot_size: u64,
    pub bid: String,
    pub ask: String,
    pub spread_ticks: u64,
    /// Lots on the thinner side of the best level.
    pub depth_lots: u64,
    pub quote_age_ms: i64,
    pub open_interest: Option<u64>,
    /// Cash one lot needs at the ask, with the buy fee.
    pub lot_cash: String,
    pub affordable_lots: u64,
    /// Fees and slippage on both legs plus the spread, in bps of the mid.
    pub round_trip_cost_bps: f64,
    #[serde(skip)]
    pub mid: f64,
    #[serde(skip)]
    pub strike_amount: Amount,
    #[serde(skip)]
    pub bid_amount: Amount,
    #[serde(skip)]
    pub ask_amount: Amount,
    #[serde(skip)]
    pub lot_cash_amount: Amount,
}

fn number(value: Amount) -> f64 {
    value.to_f64()
}

fn date(value: ExchangeDate) -> Result<NaiveDate> {
    Ok(NaiveDate::parse_from_str(&value.to_string(), "%Y-%m-%d")?)
}

/// The catalog's strikes in order, and the index of the one closest to spot.
fn ladder(catalog: &OptionCatalog, spot: f64) -> Result<(Vec<Price>, usize)> {
    let mut strikes: Vec<Price> = catalog.contracts.values().map(|c| c.strike).collect();
    strikes.sort();
    strikes.dedup();
    let atm = strikes
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            (number(a.amount()) - spot)
                .abs()
                .total_cmp(&(number(b.amount()) - spot).abs())
        })
        .map(|(index, _)| index)
        .ok_or("option_chain_empty")?;
    Ok((strikes, atm))
}

/// The contracts within `strikes_near` strikes of the strike closest to spot.
pub(crate) fn near_keys(
    catalog: &OptionCatalog,
    spot: Price,
    strikes_near: usize,
) -> Result<Vec<String>> {
    let (strikes, atm) = ladder(catalog, number(spot.amount()))?;
    let near =
        &strikes[atm.saturating_sub(strikes_near)..(atm + strikes_near + 1).min(strikes.len())];
    Ok(catalog
        .contracts
        .values()
        .filter(|contract| near.contains(&contract.strike))
        .map(|contract| contract.key.clone())
        .collect())
}

/// The chain within `strikes_near` strikes of the strike closest to spot.
pub(crate) fn near_money(
    catalog: &OptionCatalog,
    scanner: &Scanner,
    portfolio: &Portfolio,
    spot: &SpotQuote,
    session: NaiveDate,
    now: i64,
    strikes_near: usize,
) -> Result<Chain> {
    let spot_value = number(spot.price.amount());
    let (strikes, atm) = ladder(catalog, spot_value)?;
    let mut rows = Vec::new();
    let spendable_cash = portfolio.sleeve_spendable_cash(SleeveId::Options, now)?;
    for contract in catalog.contracts.values() {
        let index = strikes.binary_search(&contract.strike).unwrap_or(atm);
        let offset = index as i64 - atm as i64;
        if offset.unsigned_abs() as usize > strikes_near {
            continue;
        }
        let Some(sample) = scanner.samples.get(&contract.key) else {
            continue;
        };
        let Some(quote) = sample.executable.as_ref() else {
            continue;
        };
        let age = now.saturating_sub(quote.receipt);
        if !(0..=SCREEN_MAX_AGE_MS).contains(&age) || quote.bid >= quote.ask {
            continue;
        }
        let fees = portfolio.fee_policy(&contract.key)?;
        let lot = Amount::from_unsigned(contract.lot_size);
        let turnover = Money::try_from(quote.ask.amount().checked_mul(lot)?)?;
        let lot_cash =
            fees.cash_requirement(turnover, CostKind::delivery(CostClass::Option), false, 0)?;
        let round_trip =
            fees.cash_requirement(turnover, CostKind::delivery(CostClass::Option), true, 2)?;
        let (bid, ask) = (number(quote.bid.amount()), number(quote.ask.amount()));
        let mid = (bid + ask) / 2.0;
        let spread = quote.ask.amount().checked_sub(quote.bid.amount())?;
        let turnover_value = number(turnover.amount());
        let fee_bps = (number(round_trip.amount()) - turnover_value) / turnover_value * 1e4;
        rows.push(ChainRow {
            instrument_key: contract.key.clone(),
            option: match contract.option {
                InstrumentKind::Call => "call",
                _ => "put",
            },
            strike: contract.strike.amount().to_string(),
            offset,
            lot_size: contract.lot_size,
            bid: quote.bid.amount().to_string(),
            ask: quote.ask.amount().to_string(),
            spread_ticks: (number(spread) / number(contract.tick.amount())).round() as u64,
            depth_lots: quote.bid_units.min(quote.ask_units) / contract.lot_size.max(1),
            quote_age_ms: age,
            open_interest: sample.open_interest,
            lot_cash: lot_cash.amount().to_string(),
            affordable_lots: fees.affordable_cash_lots(
                Price::try_from(turnover.amount())?,
                // Execution sizes an option buy from the options sleeve's
                // settled cash, so the screen does too: a row the sleeve cannot
                // pay for is never a signal.
                spendable_cash,
                i64::MAX,
                CostKind::delivery(CostClass::Option),
                false,
                0,
            )?,
            round_trip_cost_bps: ((fee_bps + (ask - bid) / mid * 1e4) * 100.0).round() / 100.0,
            mid,
            strike_amount: contract.strike.amount(),
            bid_amount: quote.bid.amount(),
            ask_amount: quote.ask.amount(),
            lot_cash_amount: lot_cash.amount(),
        });
    }
    rows.sort_by(|a, b| (a.offset, a.option).cmp(&(b.offset, b.option)));
    let expiry = date(catalog.expiry)?;
    Ok(Chain {
        underlying_key: spot.key.clone(),
        spot: spot.price.amount().to_string(),
        spot_age_ms: now.saturating_sub(spot.received_at),
        expiry: catalog.expiry,
        days_to_expiry: (expiry - session).num_days(),
        expiry_day: expiry == session,
        atm_strike: strikes[atm].amount().to_string(),
        rows,
        spot_value,
        spot_amount: spot.price.amount(),
        atm_strike_amount: strikes[atm].amount(),
    })
}
