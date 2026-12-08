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

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake(Vec<Observed>);

    impl IntradayArchive for Fake {
        fn spots(&mut self, _: NaiveDate, from_ms: i64, to_ms: i64) -> Result<Vec<Observed>> {
            Ok(self
                .0
                .drain(..)
                .filter(|row| (from_ms..to_ms).contains(&row.receipt_ms))
                .collect())
        }
        fn cash(&mut self, _: i64, _: i64) -> Result<Vec<Observed>> {
            Err("archive_connection_failed".into())
        }
    }

    #[test]
    fn a_mid_session_restart_keeps_spot_bars_from_the_open() {
        let session: NaiveDate = "2026-12-07".parse().unwrap();
        let open = nivra_core::time::ist_midnight_ms(session) + 555 * 60_000;
        let key = "NSE_INDEX|Nifty 50";
        let at = |offset_ms: i64, price: &str| Observed {
            key: key.into(),
            price: Price::parse(price).unwrap(),
            receipt_ms: open + offset_ms,
        };
        let new_store = || {
            let mut store = FeatureStore::new(Default::default()).unwrap();
            // The restart's store begins at the restart, an hour in.
            store.reset_for_session_at(session, Some(open + 3_600_000), Some(open));
            store
        };
        let (mut cash, mut index) = (new_store(), new_store());
        let mut archive = Fake(vec![
            at(1_000, "26010"),
            at(20_000, "26030"),
            at(40_000, "25990"),
            at(59_000, "26005"),
            at(61_000, "26020"),
            at(3_700_000, "26100"),
        ]);
        let status = restore_from(
            &mut archive,
            session,
            (open, open + 3_600_000),
            &mut cash,
            &mut index,
        );
        assert_eq!(status["spot"]["observations"], 5, "{status}");
        // The cash source failed: reported, and its store is untouched.
        assert_eq!(status["status"], "partial");
        assert_eq!(status["cash"]["reason"], "archive_connection_failed");
        assert!(cash.bars("NSE_EQ|ANY").is_none());
        let bars = index.bars(key).unwrap();
        assert_eq!(bars.len(), 2);
        let first = &bars[0];
        assert_eq!(
            first.start_minute(),
            555,
            "spot_bars_from stays at the open"
        );
        assert_eq!(
            (first.open(), first.high(), first.low(), first.close()),
            (26010.0, 26030.0, 25990.0, 26005.0)
        );
        // Original receipts only: a live tick after them extends the day.
        assert_eq!(index.last_receipt(key), Some(open + 61_000));
        super::super::super::observe_feature(
            &mut index,
            key,
            Price::parse("26040").unwrap(),
            open + 3_600_500,
        );
        assert_eq!(index.bars(key).unwrap().len(), 3);
    }

    #[test]
    #[ignore = "requires TimescaleDB at NIVRA_ARCHIVE_TEST_URL"]
    fn the_archive_replays_each_minutes_extremes_and_the_poll_spots() -> Result<()> {
        use nivra_store::market_archive::options::OptionSpot;
        let dir = tempfile::tempdir()?;
        let settings = crate::runtime::market_archive::test_settings(dir.path())?;
        let mut db = crate::runtime::market_archive::connect(&settings)?;
        nivra_store::market_archive::init(&mut db)?;
        let session: NaiveDate = "2026-12-07".parse()?;
        let open = nivra_core::time::ist_midnight_ms(session) + 555 * 60_000;
        db.batch_execute(&format!(
            "INSERT INTO instruments (key) VALUES ('NSE_EQ|CASH');
             INSERT INTO receipts (kind, requested_ms, received_ms, sha256, body)
                 VALUES (1, {open}, {open}, decode(repeat('7a', 32), 'hex'), 'r'::bytea);"
        ))?;
        // One minute of REST and pushed rows: open 100.00, high 103, low 99,
        // close 101; a second minute with one row; one row before the open.
        for (table, at, ltp) in [
            ("quote_obs", open - 5_000, 9_000),
            ("quote_obs", open + 1_000, 10_000),
            ("feed_obs", open + 10_000, 10_300),
            ("quote_obs", open + 20_000, 10_100),
            ("feed_obs", open + 30_000, 9_900),
            ("quote_obs", open + 50_000, 10_050),
            ("feed_obs", open + 59_000, 10_100),
            ("quote_obs", open + 61_000, 10_200),
        ] {
            let (columns, values) = if table == "quote_obs" {
                ("lower_circuit, upper_circuit", "1, 100000")
            } else {
                ("deeper_bids", "'[]'::jsonb")
            };
            db.batch_execute(&format!(
                "INSERT INTO {table} (instrument_id, receipt_ms, source_ms, purpose, ltp,
                     volume, receipt_id, {columns})
                 SELECT id, {at}, {at}, 1, {ltp}, 1, (SELECT max(id) FROM receipts), {values}
                 FROM instruments WHERE key = 'NSE_EQ|CASH'"
            ))?;
        }
        let spot = |offset: i64, price: &str| -> Result<serde_json::Value> {
            Ok(
                json!({"requested_ms":open + offset,"rows":[],"spot":serde_json::to_value(OptionSpot {
                key: "NSE_INDEX|Nifty 50".into(),
                price: Price::parse(price)?,
                source_ms: open + offset,
                receipt_ms: open + offset,
            })?}),
            )
        };
        for (offset, price) in [(2_000, "26010"), (65_000, "26020")] {
            db.execute(
                "INSERT INTO option_evidence (session, at_ms, kind, body, quotes, missing_quotes, has_spot)
                 VALUES ($1, $2, 'poll', $3, 0, 0, true)",
                &[&session, &(open + offset), &spot(offset, price)?],
            )?;
        }
        let new_store = || -> Result<FeatureStore> {
            let mut store = FeatureStore::new(Default::default())?;
            store.reset_for_session_at(session, Some(open + 120_000), Some(open));
            Ok(store)
        };
        let (mut cash, mut index) = (new_store()?, new_store()?);
        let status = restore_from(
            &mut Archive(db),
            session,
            (open, open + 120_000),
            &mut cash,
            &mut index,
        );
        assert_eq!(status["status"], "restored", "{status}");
        assert_eq!(status["spot"]["observations"], 2);
        let bars = cash.bars("NSE_EQ|CASH").ok_or("no cash bars")?;
        assert_eq!(bars.len(), 2);
        assert_eq!(bars[0].start_minute(), 555);
        assert_eq!(
            (
                bars[0].open(),
                bars[0].high(),
                bars[0].low(),
                bars[0].close()
            ),
            (100.0, 103.0, 99.0, 101.0)
        );
        assert_eq!(cash.last_receipt("NSE_EQ|CASH"), Some(open + 61_000));
        let spot_bars = index.bars("NSE_INDEX|Nifty 50").ok_or("no spot bars")?;
        assert_eq!(spot_bars[0].start_minute(), 555);
        Ok(())
    }
}
