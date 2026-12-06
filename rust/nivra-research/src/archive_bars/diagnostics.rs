//! Calendar-year and worst-episode views of a bar run's daily P&L, so a
//! research turn can see where a strategy loses without reading the report.
use super::*;
use chrono::{Datelike, NaiveDate};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Year {
    pub year: i32,
    pub net_pnl: Amount,
    /// Largest fall from the year's running peak, in bps of capital.
    pub max_drawdown_bps: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Drawdown {
    pub peak_date: NaiveDate,
    pub trough_date: NaiveDate,
    pub drawdown_bps: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostics {
    pub yearly: Vec<Year>,
    /// The deepest peak-to-trough fall at daily closes; absent when equity
    /// never closed below a prior peak.
    pub worst_drawdown: Option<Drawdown>,
}

/// Stitch `daily_net_pnl` onto one curve starting at `capital` and measure it.
/// Split books restart at capital, so their daily changes chain without a
/// false jump at the boundary.
pub fn diagnostics(daily_net_pnl: &[(NaiveDate, Amount)], capital: Amount) -> Result<Diagnostics> {
    if capital <= Amount::ZERO {
        return Err("archive_bars_capital_invalid".into());
    }
    let bps = |fall: Amount| -> Result<i64> {
        let value = fall
            .checked_mul(Amount::from_integer(10_000))?
            .checked_floor_ratio(capital)?;
        Ok(i64::try_from(value).unwrap_or(i64::MAX))
    };
    let mut days = daily_net_pnl.to_vec();
    days.sort_by_key(|(day, _)| *day);
    let mut out = Diagnostics::default();
    let mut equity = capital;
    let Some(&(first, _)) = days.first() else {
        return Ok(out);
    };
    let (mut peak, mut peak_date) = (capital, first);
    let mut year_peak = capital;
    for (day, pnl) in days {
        if out.yearly.last().is_none_or(|y| y.year != day.year()) {
            out.yearly.push(Year {
                year: day.year(),
                net_pnl: Amount::ZERO,
                max_drawdown_bps: 0,
            });
            year_peak = equity;
        }
        equity = equity.checked_add(pnl)?;
        let year = out.yearly.last_mut().expect("pushed above");
        year.net_pnl = year.net_pnl.checked_add(pnl)?;
        year_peak = year_peak.max(equity);
        year.max_drawdown_bps = year
            .max_drawdown_bps
            .max(bps(year_peak.checked_sub(equity)?)?);
        if equity > peak {
            (peak, peak_date) = (equity, day);
        }
        let fall = bps(peak.checked_sub(equity)?)?;
        if fall > out.worst_drawdown.as_ref().map_or(0, |d| d.drawdown_bps) {
            out.worst_drawdown = Some(Drawdown {
                peak_date,
                trough_date: day,
                drawdown_bps: fall,
            });
        }
    }
    Ok(out)
}

#[derive(Deserialize)]
struct Series {
    daily_net_pnl: Vec<(NaiveDate, Amount)>,
}

#[derive(Deserialize)]
struct ReportSeries {
    capital: Amount,
    training: Series,
    test: Series,
    #[serde(default)]
    folds: Vec<Series>,
}

/// [`diagnostics`] over every split of a bar report: training, then the test
/// and its later folds.
pub fn report_diagnostics(report: &[u8]) -> Result<Diagnostics> {
    let report: ReportSeries =
        serde_json::from_slice(report).map_err(|_| "archive_bars_report_invalid")?;
    let days: Vec<_> = std::iter::once(report.training)
        .chain(std::iter::once(report.test))
        .chain(report.folds)
        .flat_map(|series| series.daily_net_pnl)
        .collect();
    diagnostics(&days, report.capital)
}
