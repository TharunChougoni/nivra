use super::super::{Result, data, history_download};
use chrono::DateTime;
use nivra_core::finance::{Amount, Price};
use nivra_store::market_archive::{
    CandleBar, CandleBatch, CandleUnit, FeedBatch, FeedBidLevel, FeedObservation, FeedPurpose,
    QuoteBatch, QuoteObservation, QuotePurpose, Receipt, ReplayQuoteFields,
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Deserialize)]
struct ArchivedQuote {
    source: String,
    purpose: String,
    requested_ms: i64,
    received_ms: i64,
    body: String,
}

/// Keep provider decimal noise in the receipt and round archive prices to paise.
pub(in crate::runtime) fn paise(amount: Amount) -> Result<i64> {
    if amount < Amount::ZERO {
        return Err("archive_price_negative".into());
    }
    let rounded = amount.checked_add(Amount::parse("0.005")?)?;
    Ok(i64::try_from(
        rounded.checked_floor_ratio(Amount::parse("0.01")?)?,
    )?)
}

fn price(field: &Value) -> Result<i64> {
    if !field.is_number() {
        return Err("archive_price_invalid".into());
    }
    paise(nivra_core::execution::number(field)?)
}

pub(in crate::runtime) fn positive_paise(amount: Amount) -> Result<i64> {
    let value = paise(amount)?;
    if value == 0 {
        return Err("archive_price_below_one_paisa".into());
    }
    Ok(value)
}

fn quote_quantity(field: &Value) -> Option<i64> {
    i64::try_from(nivra_core::intraday::json_quantity(field)?).ok()
}

/// The replay fields of one row, with the session VWAP quantized to paise
/// here rather than left as the binary noise a `double precision` column kept.
fn replay_fields(row: &Value) -> Result<ReplayQuoteFields> {
    Ok(ReplayQuoteFields {
        session_vwap: nivra_core::execution::session_vwap(row)
            .map(|vwap| positive_paise(vwap.amount()))
            .transpose()?,
        total_buy_qty: quote_quantity(&row["total_buy_quantity"]),
        total_sell_qty: quote_quantity(&row["total_sell_quantity"]),
    })
}

fn quantity(field: &Value) -> Result<i64> {
    Ok(i64::try_from(
        field.as_u64().ok_or("archive_quantity_invalid")?,
    )?)
}

fn depth_columns(level: Option<(Price, u64)>) -> Result<(Option<i64>, Option<i64>)> {
    match level {
        Some((price, quantity)) => Ok((
            Some(positive_paise(price.amount())?),
            Some(i64::try_from(quantity)?),
        )),
        None => Ok((None, None)),
    }
}

fn validate_receipt_times(requested_ms: i64, received_ms: i64) -> Result<()> {
    if requested_ms < 0 || received_ms < requested_ms {
        return Err("archive_receipt_time_invalid".into());
    }
    Ok(())
}

/// Keep the exact body while normalizing only observations with a valid,
/// unambiguous instrument identity.
pub(in crate::runtime) fn capture_quotes(raw: &str) -> Result<QuoteBatch<'_>> {
    let archive: ArchivedQuote = serde_json::from_str(raw)?;
    validate_receipt_times(archive.requested_ms, archive.received_ms)?;
    if archive.source != "upstox-readonly-v1" {
        return Err("archive_quote_source_invalid".into());
    }
    let purpose = match archive.purpose.as_str() {
        "scanner" => QuotePurpose::Scanner,
        "execution_or_protection" => QuotePurpose::ExecutionOrProtection,
        "scanner_metadata" => QuotePurpose::ScannerMetadata,
        "research_observation" => QuotePurpose::ResearchObservation,
        _ => return Err("archive_quote_purpose_invalid".into()),
    };
    let body: Value = serde_json::from_str(&archive.body)?;
    let unique = quote_rows(&body)?;
    let observations = unique
        .into_iter()
        .filter_map(|(key, row)| quote_observation(key, row?, archive.received_ms).ok())
        .collect();
    Ok(QuoteBatch {
        receipt: Receipt::new(archive.requested_ms, archive.received_ms, raw.as_bytes()),
        purpose,
        observations,
    })
}

/// The two envelopes the spool and the archive writer accept.
pub(in crate::runtime) enum Captured<'a> {
    Quotes(QuoteBatch<'a>),
    Feed(FeedBatch<'a>),
}

#[derive(Deserialize)]
struct EnvelopeSource {
    source: String,
}

/// Dispatch an archived receipt by the source that wrote it.
pub(in crate::runtime) fn capture(raw: &str) -> Result<Captured<'_>> {
    let envelope: EnvelopeSource = serde_json::from_str(raw)?;
    match envelope.source.as_str() {
        "upstox-readonly-v1" => Ok(Captured::Quotes(capture_quotes(raw)?)),
        crate::runtime::market_feed::archive::SOURCE => Ok(Captured::Feed(capture_feed(raw)?)),
        _ => Err("archive_quote_source_invalid".into()),
    }
}

#[derive(Deserialize)]
struct ArchivedFeed {
    source: String,
    purpose: String,
    received_ms: i64,
    observations: Vec<ArchivedFeedRow>,
}

#[derive(Deserialize)]
struct ArchivedFeedRow {
    instrument_key: String,
    source_ms: i64,
    ltp: i64,
    bid: Option<i64>,
    ask: Option<i64>,
    bid_qty: Option<i64>,
    ask_qty: Option<i64>,
    volume: i64,
    open_interest: Option<i64>,
    #[serde(default)]
    deeper_bids: Vec<ArchivedFeedLevel>,
    #[serde(default)]
    session_vwap: Option<i64>,
    #[serde(default)]
    total_buy_qty: Option<i64>,
    #[serde(default)]
    total_sell_qty: Option<i64>,
}

#[derive(Deserialize)]
struct ArchivedFeedLevel {
    price: i64,
    units: i64,
}

fn feed_side(price: Option<i64>, qty: Option<i64>) -> Result<(Option<i64>, Option<i64>)> {
    match (price, qty) {
        (None, None) => Ok((None, None)),
        (Some(price), Some(qty)) if price > 0 && qty > 0 => Ok((Some(price), Some(qty))),
        _ => Err("archive_feed_touch_invalid".into()),
    }
}

fn feed_levels(levels: &[ArchivedFeedLevel], bid: Option<i64>) -> Result<Vec<FeedBidLevel>> {
    if levels.is_empty() {
        return Ok(Vec::new());
    }
    let Some(bid) = bid.filter(|_| levels.len() <= 4) else {
        return Err("archive_feed_depth_invalid".into());
    };
    levels
        .iter()
        .try_fold(Vec::with_capacity(levels.len()), |mut kept, level| {
            let previous = kept.last().map_or(bid, |level: &FeedBidLevel| level.price);
            if level.price <= 0 || level.units <= 0 || level.price > previous {
                return Err("archive_feed_depth_invalid".into());
            }
            kept.push(FeedBidLevel {
                price: level.price,
                units: level.units,
            });
            Ok(kept)
        })
}

fn feed_observation(row: ArchivedFeedRow, received_ms: i64) -> Result<FeedObservation> {
    // A pushed frame with an impossible clock is not archived; the live feed
    // drops it for the same reason.
    if !(0..=received_ms).contains(&row.source_ms) || row.instrument_key.is_empty() {
        return Err("archive_feed_clock_invalid".into());
    }
    if row.ltp < 0 || row.volume < 0 || row.open_interest.is_some_and(|oi| oi < 0) {
        return Err("archive_feed_value_invalid".into());
    }
    let (bid, bid_qty) = feed_side(row.bid, row.bid_qty)?;
    let (ask, ask_qty) = feed_side(row.ask, row.ask_qty)?;
    if bid.zip(ask).is_some_and(|(bid, ask)| bid > ask) {
        return Err("archive_feed_touch_invalid".into());
    }
    if row.session_vwap.is_some_and(|vwap| vwap < 0) {
        return Err("archive_feed_value_invalid".into());
    }
    let deeper_bids = feed_levels(&row.deeper_bids, bid)?;
    Ok(FeedObservation {
        instrument_key: row.instrument_key,
        source_ms: row.source_ms,
        ltp: row.ltp,
        bid,
        ask,
        bid_qty,
        ask_qty,
        volume: row.volume,
        open_interest: row.open_interest,
        deeper_bids,
        replay: ReplayQuoteFields {
            session_vwap: row.session_vwap,
            total_buy_qty: row.total_buy_qty,
            total_sell_qty: row.total_sell_qty,
        },
    })
}

/// Keep the pushed frame's bytes and normalize the depth it carried.
pub(in crate::runtime) fn capture_feed(raw: &str) -> Result<FeedBatch<'_>> {
    let archive: ArchivedFeed = serde_json::from_str(raw)?;
    if archive.source != crate::runtime::market_feed::archive::SOURCE
        || archive.received_ms < 0
        || archive.observations.is_empty()
    {
        return Err("archive_feed_envelope_invalid".into());
    }
    let purpose = match archive.purpose.as_str() {
        "shortlist" => FeedPurpose::Shortlist,
        "held" => FeedPurpose::Held,
        _ => return Err("archive_feed_purpose_invalid".into()),
    };
    let observations = archive
        .observations
        .into_iter()
        .map(|row| feed_observation(row, archive.received_ms))
        .collect::<Result<Vec<_>>>()?;
    Ok(FeedBatch {
        receipt: Receipt::new(archive.received_ms, archive.received_ms, raw.as_bytes()),
        purpose,
        observations,
    })
}

fn quote_rows(body: &Value) -> Result<BTreeMap<&str, Option<&Value>>> {
    if body["status"] != "success" {
        return Err("quote_status".into());
    }
    let rows = body["data"].as_object().ok_or("quote_data")?;
    let mut unique = BTreeMap::new();
    for row in rows.values() {
        let Some(key) = row["instrument_token"]
            .as_str()
            .filter(|key| !key.is_empty())
        else {
            continue;
        };
        unique
            .entry(key)
            .and_modify(|row| *row = None)
            .or_insert(Some(row));
    }
    Ok(unique)
}

pub(in crate::runtime) fn backfill_fields(raw: &str) -> Result<Vec<(String, ReplayQuoteFields)>> {
    let archive: ArchivedQuote = serde_json::from_str(raw)?;
    let body: Value = serde_json::from_str(&archive.body)?;
    quote_rows(&body)?
        .into_iter()
        .filter_map(|(key, row)| row.map(|row| (key.to_owned(), row)))
        .map(|(key, row)| Ok((key, replay_fields(row)?)))
        .collect()
}

fn quote_observation(key: &str, row: &Value, received_ms: i64) -> Result<QuoteObservation> {
    let source_ms = data::quote_source(row)?;
    let best_bid = data::quote_depth(row, "buy")?;
    let best_ask = data::quote_depth(row, "sell")?;
    if !(0..=received_ms).contains(&source_ms)
        || best_bid.zip(best_ask).is_some_and(|(b, a)| b.0 > a.0)
    {
        return Err("archive_quote_values_invalid".into());
    }
    let (bid, bid_qty) = depth_columns(best_bid)?;
    let (ask, ask_qty) = depth_columns(best_ask)?;
    let lower_circuit = price(&row["lower_circuit_limit"])?;
    let upper_circuit = price(&row["upper_circuit_limit"])?;
    if lower_circuit > upper_circuit {
        return Err("archive_quote_circuit_invalid".into());
    }
    Ok(QuoteObservation {
        instrument_key: key.to_owned(),
        source_ms,
        ltp: price(&row["last_price"])?,
        bid,
        ask,
        bid_qty,
        ask_qty,
        volume: quote_quantity(&row["volume"]).ok_or("archive_quantity_invalid")?,
        lower_circuit,
        upper_circuit,
        replay: replay_fields(row)?,
    })
}

/// Normalize an immutable history-download receipt without reserializing it.
pub(crate) fn candles(raw: &str) -> Result<CandleBatch<'_>> {
    let receipt: history_download::Receipt = serde_json::from_str(raw)?;
    validate_receipt_times(receipt.requested_ms, receipt.received_ms)?;
    let unit = match receipt.unit.as_str() {
        "days" => CandleUnit::Daily,
        "minutes" => CandleUnit::Minute,
        _ => return Err("archive_candle_unit_invalid".into()),
    };
    if receipt.start > receipt.end
        || receipt.key.is_empty()
        || history_download::window_end(receipt.start, receipt.end, &receipt.unit)? != receipt.end
    {
        return Err("archive_candle_range_invalid".into());
    }
    let bars = history_download::candles(&receipt)?
        .into_iter()
        .map(|(day, row)| -> Result<CandleBar> {
            let price = |index: usize| positive_paise(nivra_core::execution::number(&row[index])?);
            Ok(CandleBar {
                day,
                bar_ms: DateTime::parse_from_rfc3339(row[0].as_str().ok_or("history_timestamp")?)?
                    .timestamp_millis(),
                o: price(1)?,
                h: price(2)?,
                l: price(3)?,
                c: price(4)?,
                volume: quantity(&row[5])?,
                oi: quantity(&row[6])?,
            })
        })
        .collect::<Result<_>>()?;
    Ok(CandleBatch {
        receipt: Receipt::new(receipt.requested_ms, receipt.received_ms, raw.as_bytes()),
        instrument_key: receipt.key,
        unit,
        start: receipt.start,
        end: receipt.end,
        bars,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn quote_receipt_preserves_clock_purpose_and_empty_depth() {
        let mut archive = json!({
            "source": "upstox-readonly-v1",
            "purpose": "scanner_metadata",
            "requested_ms": 1697673120000_i64,
            "received_ms": 1697673120010_i64,
            "body": include_str!("../../../../../fixtures/upstox_full_quote_doc_example.json"),
        });
        let raw = archive.to_string();
        let batch = capture_quotes(&raw).unwrap();
        assert_eq!(batch.purpose, QuotePurpose::ScannerMetadata);
        assert_eq!(batch.receipt.requested_ms, 1697673120000);
        assert_eq!(batch.receipt.received_ms, 1697673120010);
        assert_eq!(batch.receipt.body, raw.as_bytes());
        assert_eq!(
            batch.observations,
            [QuoteObservation {
                instrument_key: "NSE_EQ|INE848E01016".into(),
                source_ms: 1697673111099,
                ltp: 5205,
                bid: Some(5205),
                ask: None,
                bid_qty: Some(6917),
                ask_qty: None,
                volume: 24123697,
                lower_circuit: 4250,
                upper_circuit: 6370,
                replay: ReplayQuoteFields {
                    session_vwap: Some(5_256),
                    total_buy_qty: Some(6917),
                    total_sell_qty: Some(0),
                },
            }]
        );

        let mut body: Value = serde_json::from_str(archive["body"].as_str().unwrap()).unwrap();
        body["data"]["NSE_EQ:NHPC"]["depth"]["sell"] = json!([{"quantity": 1, "price": 51.90}]);
        archive["body"] = json!(body.to_string());
        let invalid = archive.to_string();
        let partial = capture_quotes(&invalid).unwrap();
        assert!(partial.observations.is_empty());
        assert_eq!(partial.receipt.body, invalid.as_bytes());
        archive["received_ms"] = json!(0);
        assert!(capture_quotes(&archive.to_string()).is_err());
    }

    #[test]
    fn capture_keeps_future_dated_provider_bytes_without_normalizing_the_observation() {
        let mut body: Value = serde_json::from_str(include_str!(
            "../../../../../fixtures/upstox_full_quote_doc_example.json"
        ))
        .unwrap();
        body["data"]["NSE_EQ:NHPC"]["timestamp"] = json!(1697673120011_i64);
        let raw = json!({
            "source": "upstox-readonly-v1",
            "purpose": "scanner_metadata",
            "requested_ms": 1697673120000_i64,
            "received_ms": 1697673120010_i64,
            "body": body.to_string(),
        })
        .to_string();
        let batch = capture_quotes(&raw).unwrap();
        assert_eq!(batch.receipt.body, raw.as_bytes());
        assert_eq!(batch.observations, []);
    }

    #[test]
    fn capture_preserves_observations_when_an_unrelated_row_has_no_identity() {
        let mut body: Value = serde_json::from_str(include_str!(
            "../../../../../fixtures/upstox_full_quote_doc_example.json"
        ))
        .unwrap();
        body["data"]["unidentified"] = Value::Null;
        let envelope = |body: &Value| {
            json!({
                "source":"upstox-readonly-v1","purpose":"scanner_metadata",
                "requested_ms":1697673120000_i64,"received_ms":1697673120010_i64,
                "body":body.to_string(),
            })
            .to_string()
        };
        let raw = envelope(&body);
        let batch = capture_quotes(&raw).unwrap();
        assert_eq!(batch.receipt.body, raw.as_bytes());
        assert_eq!(batch.observations.len(), 1);

        body["data"]["duplicate"] = body["data"]["NSE_EQ:NHPC"].clone();
        let raw = envelope(&body);
        let batch = capture_quotes(&raw).unwrap();
        assert_eq!(batch.receipt.body, raw.as_bytes());
        assert!(batch.observations.is_empty());
    }

    #[test]
    fn candle_receipts_reuse_history_validation() {
        let raw = include_str!("../../../../../fixtures/market-archive-candle-receipt.json");
        let batch = candles(raw).unwrap();
        assert_eq!(batch.instrument_key, "NSE_EQ|INF204KB14I2");
        assert_eq!(batch.unit, CandleUnit::Minute);
        assert_eq!(batch.receipt.body, raw.as_bytes());
        let expected = CandleBar {
            day: "2026-10-16".parse().unwrap(),
            bar_ms: 1792122300000,
            o: 30010,
            h: 30325,
            l: 29995,
            c: 30100,
            volume: 1588,
            oi: 0,
        };
        assert_eq!(batch.bars, std::slice::from_ref(&expected));

        let mut daily: Value = serde_json::from_str(raw).unwrap();
        daily["unit"] = json!("days");
        let body = daily["body"]
            .as_str()
            .unwrap()
            .replace("09:15:00", "00:00:00");
        daily["body"] = json!(body);
        assert!(candles(&daily.to_string()).is_err());
        daily["body_sha256"] = json!(super::super::super::digest(body.as_bytes()));
        let daily_raw = daily.to_string();
        let batch = candles(&daily_raw).unwrap();
        assert_eq!(batch.unit, CandleUnit::Daily);
        assert_eq!(
            batch.bars,
            [CandleBar {
                bar_ms: 1792089000000,
                ..expected
            }]
        );
        daily["end"] = json!("2026-10-15");
        assert!(candles(&daily.to_string()).is_err());
    }

    #[test]
    fn a_market_field_keeps_its_paise_from_the_live_row_to_the_replay() {
        use nivra_core::execution::MarketFields;
        // One provider print at paise precision: a two-paise spread around a
        // 99.23 average price.
        let row = json!({
            "instrument_token": "NSE_EQ|PAISE78",
            "last_price": 99.23,
            "average_price": 99.23,
            "volume": 500,
            "lower_circuit_limit": 80.0,
            "upper_circuit_limit": 120.0,
            "total_buy_quantity": 60,
            "total_sell_quantity": 40,
            "depth": {
                "buy": [{"price": 99.22, "quantity": 10}],
                "sell": [{"price": 99.24, "quantity": 20}],
            },
        });
        let live = MarketFields::from_row(&row).unwrap();
        // The archive writes whole paise, like every other price in the row.
        assert_eq!(replay_fields(&row).unwrap().session_vwap, Some(9_923));
        assert_eq!(
            depth_columns(data::quote_depth(&row, "buy").unwrap())
                .unwrap()
                .0,
            Some(9_922)
        );
        assert_eq!(
            depth_columns(data::quote_depth(&row, "sell").unwrap())
                .unwrap()
                .0,
            Some(9_924)
        );
        // A replay widens the stored paise back to the price it observed, so
        // the live reading, its receipt and the replay agree exactly.
        let exact = |price: Option<Price>| price.map(|price| price.amount());
        assert_eq!(exact(live.session_vwap), Some(Amount::from_paise(9_923)));
        assert_eq!(exact(live.best_bid), Some(Amount::from_paise(9_922)));
        assert_eq!(exact(live.best_ask), Some(Amount::from_paise(9_924)));
    }
}
