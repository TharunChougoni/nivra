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

/// One archived price at its original receipt.
pub(super) struct Observed {
    pub key: String,
    pub price: Price,
    pub receipt_ms: i64,
}

/// Where a restart reads the session's prices from.
pub(super) trait IntradayArchive {
    /// The index spot the option polls carried, oldest first.
    fn spots(&mut self, session: NaiveDate, from_ms: i64, to_ms: i64) -> Result<Vec<Observed>>;
    /// The cash prices that rebuild each minute's bar, oldest first.
    fn cash(&mut self, from_ms: i64, to_ms: i64) -> Result<Vec<Observed>>;
}

struct Archive(ArchiveClient);

impl IntradayArchive for Archive {
    fn spots(&mut self, session: NaiveDate, from_ms: i64, to_ms: i64) -> Result<Vec<Observed>> {
        Ok(
            intraday::option_spots(&mut self.0, session, from_ms, to_ms)?
                .into_iter()
                .map(|spot| Observed {
                    key: spot.key,
                    price: spot.price,
                    receipt_ms: spot.receipt_ms,
                })
                .collect(),
        )
    }

    fn cash(&mut self, from_ms: i64, to_ms: i64) -> Result<Vec<Observed>> {
        intraday::cash_minute_prices(&mut self.0, from_ms, to_ms)?
            .into_iter()
            .map(|row| {
                Ok(Observed {
                    price: Price::try_from(crate::runtime::market_archive::from_paise(
                        row.ltp_paise,
                    )?)?,
                    key: row.key,
                    receipt_ms: row.receipt_ms,
                })
            })
            .collect()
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

/// Replay the archived prices into the stores, index spot first. A source
/// that fails is reported and leaves its store as it was.
pub(super) fn restore_from(
    archive: &mut dyn IntradayArchive,
    session: NaiveDate,
    (from_ms, to_ms): (i64, i64),
    cash: &mut FeatureStore,
    index: &mut FeatureStore,
) -> Value {
    let mut status = json!({"status":"restored","from_ms":from_ms,"to_ms":to_ms});
    let sources: [(&str, Result<Vec<Observed>>, &mut FeatureStore); 2] = [
        ("spot", archive.spots(session, from_ms, to_ms), index),
        ("cash", archive.cash(from_ms, to_ms), cash),
    ];
    for (name, observed, store) in sources {
        match observed {
            Ok(observed) => {
                for row in &observed {
                    super::super::observe_feature(store, &row.key, row.price, row.receipt_ms);
                }
                status[name] = json!({"observations":observed.len()});
            }
            Err(error) => {
                status["status"] = json!("partial");
                status[name] = json!({"reason":failure_code(error.as_ref())});
            }
        }
    }
    status
}
