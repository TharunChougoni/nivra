//! Read-only measurement of recorded bid/ask spreads from `public.quote_obs`,
//! `public.feed_obs` and `public.option_evidence` across recorded sessions.

use super::{
    Client, Result,
    options::{ContractMaster, OptionPoll},
    require_current_version,
};
use chrono::NaiveDate;
use nivra_core::{
    finance::{Amount, Price},
    spread::{CashQuoteSample, OptionQuoteSample, SpreadEstimator, SpreadModel},
    time::{ist_date, ist_midnight_ms, ist_minute},
};
use postgres::{IsolationLevel, fallible_iterator::FallibleIterator};
use serde_json::Value;
use std::collections::BTreeMap;

/// Per-session contract index built from archived `option_evidence` master rows.
#[derive(Default)]
struct SessionMasterIndex {
    /// `instrument_key -> (expiry, strike_paise)`.
    contracts: BTreeMap<String, (NaiveDate, i64)>,
    /// Sorted, deduplicated strike ladder per expiry.
    strikes_by_expiry: BTreeMap<NaiveDate, Vec<i64>>,
}

impl SessionMasterIndex {
    fn ingest(&mut self, master: &ContractMaster) {
        for contract in &master.contracts {
            let Some(strike_paise) = price_to_paise(contract.strike) else {
                continue;
            };
            let expiry = contract.expiry.naive_date();
            self.contracts
                .insert(contract.key.clone(), (expiry, strike_paise));
            self.strikes_by_expiry
                .entry(expiry)
                .or_default()
                .push(strike_paise);
        }
        for strikes in self.strikes_by_expiry.values_mut() {
            strikes.sort_unstable();
            strikes.dedup();
        }
    }

    fn strike_offset(&self, expiry: NaiveDate, strike_paise: i64, spot_paise: i64) -> Option<i64> {
        let strikes = self.strikes_by_expiry.get(&expiry)?;
        let atm_idx = strikes
            .iter()
            .enumerate()
            .min_by_key(|(_, s)| (*s - spot_paise).abs())
            .map(|(i, _)| i as i64)?;
        let strike_idx = strikes.binary_search(&strike_paise).ok()? as i64;
        Some(strike_idx - atm_idx)
    }
}

fn price_to_paise(price: Price) -> Option<i64> {
    let ratio = price
        .amount()
        .checked_floor_ratio(Amount::from_paise(1))
        .ok()?;
    i64::try_from(ratio).ok().filter(|&p| p > 0)
}

fn ingest_option_poll(
    session: NaiveDate,
    master: &SessionMasterIndex,
    poll: &OptionPoll,
    estimator: &mut SpreadEstimator,
) {
    let Some(spot) = &poll.spot else {
        return;
    };
    let Some(spot_paise) = price_to_paise(spot.price) else {
        return;
    };
    for row in &poll.rows {
        let Some(&(expiry, strike_paise)) = master.contracts.get(&row.instrument_key) else {
            continue;
        };
        let Some(strike_offset) = master.strike_offset(expiry, strike_paise, spot_paise) else {
            continue;
        };
        let (bid, ask) = match &row.quote {
            Some(quote) => (Some(quote.bid), Some(quote.ask)),
            None => (row.bid.map(|(p, _)| p), row.ask.map(|(p, _)| p)),
        };
        let (Some(bid), Some(ask)) = (bid.and_then(price_to_paise), ask.and_then(price_to_paise))
        else {
            continue;
        };
        let dte = (expiry - session).num_days();
        estimator.observe_option(OptionQuoteSample {
            session,
            strike_offset,
            dte,
            bid_paise: bid,
            ask_paise: ask,
        });
    }
}

/// Measure recorded cash equity and Nifty option bid/ask spreads from
/// `public.quote_obs`, `public.feed_obs` and `public.option_evidence` in a
/// single read-only repeatable-read transaction.
pub fn measure_spreads(
    db: &mut Client,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
) -> Result<SpreadModel> {
    if let (Some(start), Some(end)) = (from, to)
        && start > end
    {
        return Err("spread_measure_window_invalid".into());
    }
    require_current_version(db)?;

    let from_ms = from.map(ist_midnight_ms).unwrap_or(0);
    let to_ms = to
        .and_then(|d| d.succ_opt())
        .map(|d| ist_midnight_ms(d) - 1)
        .unwrap_or(i64::MAX);
    let from_date = from.unwrap_or_else(|| NaiveDate::from_ymd_opt(1970, 1, 1).expect("epoch"));
    let to_date = to.unwrap_or_else(|| NaiveDate::from_ymd_opt(9999, 12, 31).expect("max date"));

    let mut tx = db
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()?;
    tx.batch_execute(
        "SET LOCAL work_mem = '16MB';
         SET LOCAL max_parallel_workers_per_gather = 0;
         SET LOCAL statement_timeout = '5min'",
    )?;

    let mut estimator = SpreadEstimator::default();

    // 1. Stream cash equity two-sided quotes from REST (`quote_obs`) and
    // pushed Full frames (`feed_obs`).
    {
        let mut rows = tx.query_raw(
            "SELECT i.key, q.receipt_ms, q.bid, q.ask, q.ltp, q.volume
             FROM public.quote_obs q
             JOIN public.instruments i ON i.id = q.instrument_id
             WHERE i.key LIKE 'NSE_EQ|%'
               AND q.receipt_ms BETWEEN $1 AND $2
               AND q.source_ms <= q.receipt_ms
               AND q.bid IS NOT NULL AND q.ask IS NOT NULL
               AND q.bid > 0 AND q.ask >= q.bid
             UNION ALL
             SELECT i.key, f.receipt_ms, f.bid, f.ask, f.ltp, f.volume
             FROM public.feed_obs f
             JOIN public.instruments i ON i.id = f.instrument_id
             WHERE i.key LIKE 'NSE_EQ|%'
               AND f.receipt_ms BETWEEN $1 AND $2
               AND f.bid IS NOT NULL AND f.ask IS NOT NULL
               AND f.bid > 0 AND f.ask >= f.bid",
            [&from_ms, &to_ms],
        )?;
        while let Some(row) = rows.next()? {
            let key: &str = row.get(0);
            let receipt_ms: i64 = row.get(1);
            let bid_paise: i64 = row.get(2);
            let ask_paise: i64 = row.get(3);
            let ltp: i64 = row.get(4);
            let volume: i64 = row.get(5);
            let traded_value_paise = (ltp > 0 && volume > 0).then(|| ltp.saturating_mul(volume));
            estimator.observe_cash(CashQuoteSample {
                session: ist_date(receipt_ms),
                instrument_key: key.to_owned(),
                ist_minute: ist_minute(receipt_ms),
                bid_paise,
                ask_paise,
                traded_value_paise,
            });
        }
    }

    // 2. Load option contract masters per session from `option_evidence`.
    let mut masters: BTreeMap<NaiveDate, SessionMasterIndex> = BTreeMap::new();
    {
        let mut rows = tx.query_raw(
            "SELECT session, body
             FROM public.option_evidence
             WHERE kind = 'master' AND session BETWEEN $1 AND $2
             ORDER BY session, at_ms, id",
            [&from_date, &to_date],
        )?;
        while let Some(row) = rows.next()? {
            let session: NaiveDate = row.get(0);
            let body: Value = row.get(1);
            let master: ContractMaster =
                serde_json::from_value(body).map_err(|_| "archive_option_evidence_invalid")?;
            masters.entry(session).or_default().ingest(&master);
        }
    }

    // 3. Stream option poll and held touch observations.
    if !masters.is_empty() {
        let mut rows = tx.query_raw(
            "SELECT session, body
             FROM public.option_evidence
             WHERE kind IN ('poll', 'held') AND session BETWEEN $1 AND $2
             ORDER BY session, at_ms, id",
            [&from_date, &to_date],
        )?;
        while let Some(row) = rows.next()? {
            let session: NaiveDate = row.get(0);
            let Some(master) = masters.get(&session) else {
                continue;
            };
            let body: Value = row.get(1);
            let poll: OptionPoll =
                serde_json::from_value(body).map_err(|_| "archive_option_evidence_invalid")?;
            ingest_option_poll(session, master, &poll, &mut estimator);
        }
    }

    tx.commit()?;
    Ok(estimator.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::market_archive::options::{OptionObservation, OptionSpot};
    use nivra_core::{
        execution::Quote,
        market::{InstrumentKind, OptionContract},
        time::ExchangeDate,
    };

    #[test]
    fn option_poll_ingestion_maps_strike_offset_and_dte_into_spread_model() {
        let session = NaiveDate::from_ymd_opt(2026, 11, 25).unwrap();
        let expiry = ExchangeDate::parse("2026-11-26").unwrap();
        let p = |text: &str| Price::parse(text).unwrap();
        let spot = OptionSpot {
            key: "NSE_INDEX|Nifty 50".into(),
            price: p("25000"),
            source_ms: 1_000,
            receipt_ms: 1_000,
        };
        let contract = |key: &str, strike: &str| OptionContract {
            key: key.into(),
            symbol: key.into(),
            underlying_key: "NSE_INDEX|Nifty 50".into(),
            underlying_symbol: "NIFTY".into(),
            expiry,
            strike: p(strike),
            option: InstrumentKind::Call,
            lot_size: 75,
            tick: p("0.05"),
            freeze_quantity: Some(1800),
            weekly: true,
        };
        let master = ContractMaster {
            contracts: vec![
                contract("NSE_FO|25000CE", "25000"),
                contract("NSE_FO|25050CE", "25050"),
                contract("NSE_FO|25100CE", "25100"),
                contract("NSE_FO|25150CE", "25150"),
            ],
            spot: spot.clone(),
            contract_sha256: "a".repeat(64),
            bod_sha256: "b".repeat(64),
        };
        let mut index = SessionMasterIndex::default();
        index.ingest(&master);

        let poll = OptionPoll {
            requested_ms: 1_000,
            spot: Some(spot),
            rows: vec![
                OptionObservation {
                    instrument_key: "NSE_FO|25000CE".into(),
                    source_ms: Some(1_000),
                    bid: None,
                    ask: None,
                    ltp: Some(p("100")),
                    oi: Some(1000),
                    quote: Some(Quote {
                        bid: p("99.80"),
                        ask: p("100.20"),
                        bid_units: 75,
                        deeper_bids: Vec::new(),
                        ask_units: 75,
                        source: 1_000,
                        receipt: 1_000,
                    }),
                    gap: None,
                },
                OptionObservation {
                    instrument_key: "NSE_FO|25150CE".into(),
                    source_ms: Some(1_000),
                    bid: Some((p("9.80"), 75)),
                    ask: Some((p("10.20"), 75)),
                    ltp: Some(p("10")),
                    oi: Some(500),
                    quote: None,
                    gap: None,
                },
            ],
        };

        let mut estimator = SpreadEstimator::default();
        ingest_option_poll(session, &index, &poll, &mut estimator);
        let model = estimator.finish();
        model.validate().unwrap();
        assert_eq!(model.sessions, vec![session]);
        assert_eq!(model.options.observations, 2);
        // 25000CE is ATM (offset 0), High premium (₹100), 1 DTE -> 40 bps.
        assert_eq!(model.option_spread_bps(10_000, 0, 1), 40.0);
        // 25150CE is 3 strikes away (offset 3 = Far), Low premium (₹10), 1 DTE -> 400 bps.
        assert_eq!(model.option_spread_bps(1_000, 3, 1), 400.0);
    }
}
