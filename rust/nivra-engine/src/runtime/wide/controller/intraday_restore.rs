//! Rebuild today's intraday bars when the controller starts mid-session.
//!
//! The cash and index feature stores live in memory, so a restart would
//! otherwise begin its bars at the restart and an opening-range strategy
//! could not trade the rest of the day. The archive kept every price the
//! controller saw; replaying them at their original receipt times restores
//! the bars. Nothing is invented: a minute the archive has no price for stays
//! without a bar, and an archive that cannot answer leaves the stores as they
//! were.
use super::*;
use nivra_store::market_archive::{ArchiveClient, intraday};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;

/// One archived price at its original receipt.
pub(super) struct Observed {
    pub key: Arc<str>,
    pub price: Price,
    pub receipt_ms: i64,
}

/// Where a restart reads the session's prices from. Each source streams its
/// observations in receipt order so restore never holds the session's full
/// row set in memory.
pub(super) trait IntradayArchive {
    /// The index spot the option polls carried, oldest first.
    fn spots(
        &mut self,
        session: NaiveDate,
        from_ms: i64,
        to_ms: i64,
        visit: &mut dyn FnMut(Observed) -> Result<()>,
    ) -> Result<()>;
    /// The cash prices that rebuild each minute's bar, oldest first.
    fn cash(
        &mut self,
        from_ms: i64,
        to_ms: i64,
        visit: &mut dyn FnMut(Observed) -> Result<()>,
    ) -> Result<()>;
}

struct Archive(ArchiveClient);

impl IntradayArchive for Archive {
    fn spots(
        &mut self,
        session: NaiveDate,
        from_ms: i64,
        to_ms: i64,
        visit: &mut dyn FnMut(Observed) -> Result<()>,
    ) -> Result<()> {
        let mut keys = HashSet::<Arc<str>>::new();
        for spot in intraday::option_spots(&mut self.0, session, from_ms, to_ms)? {
            let key = match keys.get(spot.key.as_str()) {
                Some(key) => Arc::clone(key),
                None => {
                    let key: Arc<str> = Arc::from(spot.key);
                    keys.insert(Arc::clone(&key));
                    key
                }
            };
            visit(Observed {
                key,
                price: spot.price,
                receipt_ms: spot.receipt_ms,
            })?;
        }
        Ok(())
    }

    fn cash(
        &mut self,
        from_ms: i64,
        to_ms: i64,
        visit: &mut dyn FnMut(Observed) -> Result<()>,
    ) -> Result<()> {
        intraday::cash_minute_prices(&mut self.0, from_ms, to_ms, |row| {
            let price =
                Price::try_from(crate::runtime::market_archive::from_paise(row.ltp_paise)?)?;
            visit(Observed {
                key: row.key,
                price,
                receipt_ms: row.receipt_ms,
            })
        })
    }
}

/// The part of today's session already past at `now`, when the controller
/// starts inside it.
fn elapsed_session(c: &Config, now: i64) -> Option<(i64, i64)> {
    let open = session_minute_ms(c, c.execution.session_start_minute)?;
    let end = session_end_ms(c)?;
    (local(now).date_naive() == c.session && now > open).then_some((open, now.min(end)))
}

/// Hydrate the session's cash and index bars from the archive, and record
/// what was restored. A start before the open, or an archive that cannot be
/// reached, changes nothing.
pub(super) fn restore(c: &Config, evidence: &mut SessionEvidence, now: i64) {
    let Some((from_ms, to_ms)) = elapsed_session(c, now) else {
        return;
    };
    let status = match c
        .market_archive
        .as_ref()
        .ok_or_else(|| "archive_not_configured".into())
        .and_then(crate::runtime::market_archive::connect)
    {
        Ok(db) => restore_from(
            &mut Archive(db),
            c.session,
            (from_ms, to_ms),
            &mut evidence.feature_store,
            &mut evidence.index_features,
        ),
        Err(error) => json!({"status":"unavailable","reason":failure_code(error.as_ref())}),
    };
    eprintln!("intraday_restore {status}");
    diagnostics::note(&c.directory, now, "intraday_restore", status);
}

/// Replay the archived prices into the stores, index spot first. Each source
/// streams observations directly into its store in bounded archive chunks; a
/// source that fails is reported as partial and stops streaming.
pub(super) fn restore_from(
    archive: &mut dyn IntradayArchive,
    session: NaiveDate,
    (from_ms, to_ms): (i64, i64),
    cash: &mut FeatureStore,
    index: &mut FeatureStore,
) -> Value {
    let mut status = json!({"status":"restored","from_ms":from_ms,"to_ms":to_ms});
    let mut spots = 0usize;
    match archive.spots(session, from_ms, to_ms, &mut |row| {
        super::super::observe_feature(index, &row.key, row.price, row.receipt_ms);
        spots += 1;
        Ok(())
    }) {
        Ok(()) => status["spot"] = json!({"observations":spots}),
        Err(error) => {
            status["status"] = json!("partial");
            status["spot"] = json!({"reason":failure_code(error.as_ref())});
        }
    }
    let mut cash_observations = 0usize;
    match archive.cash(from_ms, to_ms, &mut |row| {
        super::super::observe_feature(cash, &row.key, row.price, row.receipt_ms);
        cash_observations += 1;
        Ok(())
    }) {
        Ok(()) => status["cash"] = json!({"observations":cash_observations}),
        Err(error) => {
            status["status"] = json!("partial");
            status["cash"] = json!({"reason":failure_code(error.as_ref())});
        }
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;
    use nivra_core::feature_store::{FeatureStore, FeatureStoreSettings};

    struct FakeArchive {
        chunks: Vec<Vec<(Arc<str>, i64, i64)>>,
    }

    impl IntradayArchive for FakeArchive {
        fn spots(
            &mut self,
            _session: NaiveDate,
            _from_ms: i64,
            _to_ms: i64,
            visit: &mut dyn FnMut(Observed) -> Result<()>,
        ) -> Result<()> {
            visit(Observed {
                key: Arc::from("NSE_INDEX|Nifty 50"),
                price: Price::parse("25000").unwrap(),
                receipt_ms: 1_700_000_000_000,
            })
        }

        fn cash(
            &mut self,
            _from_ms: i64,
            _to_ms: i64,
            visit: &mut dyn FnMut(Observed) -> Result<()>,
        ) -> Result<()> {
            for chunk in &self.chunks {
                for (key, receipt_ms, ltp_paise) in chunk {
                    let price =
                        Price::try_from(crate::runtime::market_archive::from_paise(*ltp_paise)?)?;
                    visit(Observed {
                        key: Arc::clone(key),
                        price,
                        receipt_ms: *receipt_ms,
                    })?;
                }
            }
            Ok(())
        }
    }

    #[test]
    fn restore_streams_chunks_into_minute_bars() {
        let key: Arc<str> = Arc::from("NSE_EQ|SYN");
        let start = 1_700_000_000_000;
        let mut archive = FakeArchive {
            chunks: vec![
                vec![
                    (Arc::clone(&key), start, 10_000),
                    (Arc::clone(&key), start + 1_000, 10_500),
                ],
                vec![(Arc::clone(&key), start + 60_000, 9_900)],
            ],
        };
        let mut cash = FeatureStore::new(FeatureStoreSettings::default()).unwrap();
        let mut index = FeatureStore::new(FeatureStoreSettings::default()).unwrap();
        let status = restore_from(
            &mut archive,
            NaiveDate::from_ymd_opt(2023, 11, 14).unwrap(),
            (start, start + 120_000),
            &mut cash,
            &mut index,
        );
        assert_eq!(status["status"], "restored");
        assert_eq!(status["spot"]["observations"], 1);
        assert_eq!(status["cash"]["observations"], 3);
        assert_eq!(index.status()["bars_total"], 1);
        assert_eq!(cash.status()["bars_total"], 2);
        assert_eq!(cash.last_receipt("NSE_EQ|SYN"), Some(start + 60_000));
    }
}
