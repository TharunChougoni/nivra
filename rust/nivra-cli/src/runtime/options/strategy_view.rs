//! The Nifty chain as one options strategy call sees it: the contracts it may
//! buy with a fresh two-sided quote, the spot they are priced from and the
//! session's spot bars. The index trades no volume, so it has no VWAP; a
//! strategy averages the bars instead.
use super::SpotQuote;
use super::chain::{self, Chain};
use crate::runtime::{Result, local, strategy::selection::executable};
use nivra_core::{
    decision::OptionEntryTerms,
    execution::{Portfolio, Scanner},
    feature_store::FeatureStore,
    market::OptionCatalog,
    sleeve::Sleeve,
};
use serde::Serialize;

/// Strikes each side of the money a strategy sees, and whose pushed depth calls it.
pub(crate) const STRIKES_NEAR: usize = 3;

/// One minute of spot, sampled from the index ticks the host received.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub(crate) struct SpotBar {
    /// IST minute since midnight; 09:15 is 555.
    pub minute: u32,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct OptionView {
    #[serde(flatten)]
    pub chain: Chain,
    /// IST minute the session opens.
    pub open_minute: u32,
    /// Today's bars, oldest first: from the open when a mid-session restart
    /// could rebuild them from the archive, else from the restart. The last one is still
    /// forming. A minute without a tick has no bar.
    pub spot_bars: Vec<SpotBar>,
    /// Option buys filled today and the last option sell, so a strategy can
    /// bound how often it re-enters without keeping state of its own.
    pub entries_today: usize,
    pub last_exit_at_ms: Option<i64>,
}

impl OptionView {
    /// The view at `now`. A contract leaves it without a quote inside the
    /// executable bound, or when the mandate admits no new entry in it.
    pub(crate) fn capture(
        catalog: &OptionCatalog,
        scan: &Scanner,
        portfolio: &Portfolio,
        spot: &SpotQuote,
        bars: &FeatureStore,
        now: i64,
    ) -> Result<Self> {
        let session = local(now).date_naive();
        let mut chain =
            chain::near_money(catalog, scan, portfolio, spot, session, now, STRIKES_NEAR)?;
        chain.rows.retain(|row| {
            executable(scan, &row.instrument_key, now).is_some()
                && OptionEntryTerms::capture(catalog, &row.instrument_key).is_some()
        });
        let today = portfolio.fills.iter().filter(|fill| {
            Sleeve::of_key(&fill.instrument.key) == Sleeve::Options
                && local(fill.at).date_naive() == session
        });
        Ok(Self {
            chain,
            open_minute: portfolio.settings.session_start_minute,
            spot_bars: bars
                .bars(&spot.key)
                .into_iter()
                .flatten()
                .map(|bar| SpotBar {
                    minute: bar.start_minute(),
                    open: bar.open(),
                    high: bar.high(),
                    low: bar.low(),
                    close: bar.close(),
                })
                .collect(),
            entries_today: today.clone().filter(|fill| fill.buy).count(),
            last_exit_at_ms: today.filter(|fill| !fill.buy).map(|fill| fill.at).max(),
        })
    }
}
