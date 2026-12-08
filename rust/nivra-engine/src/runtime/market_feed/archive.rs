//! The pushed Full receipts the archive keeps.
//!
//! Socket B streams depth for held names, the shortlist, the option chain and
//! the derivative families. Only a held or shortlist touch changes what the
//! paper book can act on: the chain is archived as option evidence and the
//! families are context, so neither is duplicated here at frame rate.
//!
//! One envelope carries one frame's accepted points of a single purpose. It is
//! the original receipt the feed accepted, with the frame's own source and
//! receipt clocks and the prices rounded to paise like every other receipt.
use super::Point;
use crate::runtime::{Result, market_archive::normalize};
use serde::Serialize;

/// Names the envelope as a pushed frame rather than a REST response.
pub(in crate::runtime) const SOURCE: &str = "upstox-feed-full-v1";

/// Why the frame reached the book. The archive stores the value so a replay
/// reads held depth as protection and shortlist depth as a screening receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::runtime) enum Purpose {
    Shortlist,
    Held,
}

impl Purpose {
    fn name(self) -> &'static str {
        match self {
            Self::Shortlist => "shortlist",
            Self::Held => "held",
        }
    }
}

/// An envelope's header. `observations` is its last field, so its rows splice
/// in before the closing `]}`.
#[derive(Serialize)]
struct Frame {
    source: &'static str,
    purpose: &'static str,
    received_ms: i64,
    observations: [(); 0],
}

#[derive(Serialize)]
struct Row<'a> {
    instrument_key: &'a str,
    source_ms: i64,
    ltp: i64,
    bid: Option<i64>,
    ask: Option<i64>,
    bid_qty: Option<i64>,
    ask_qty: Option<i64>,
    volume: i64,
    open_interest: Option<i64>,
    deeper_bids: Vec<Level>,
    /// The frame's average price in paise, like the column that stores it.
    session_vwap: Option<i64>,
    total_buy_qty: Option<i64>,
    total_sell_qty: Option<i64>,
}

#[derive(Serialize)]
struct Level {
    price: i64,
    units: i64,
}

fn quantity(value: u64) -> Result<i64> {
    i64::try_from(value).map_err(|_| "archive_feed_quantity_invalid".into())
}

fn row<'a>(key: &'a str, point: &Point) -> Result<Row<'a>> {
    let depth = point.depth.as_ref();
    let touch = depth.and_then(|depth| depth.touch.as_ref());
    let (bid, ask, bid_qty, ask_qty, deeper_bids) = match touch {
        Some(quote) => (
            Some(normalize::positive_paise(quote.bid.amount())?),
            Some(normalize::positive_paise(quote.ask.amount())?),
            Some(quantity(quote.bid_units)?),
            Some(quantity(quote.ask_units)?),
            quote
                .deeper_bids
                .iter()
                .map(|level| {
                    Ok(Level {
                        price: normalize::positive_paise(level.price.amount())?,
                        units: quantity(level.units)?,
                    })
                })
                .collect::<Result<Vec<_>>>()?,
        ),
        None => (None, None, None, None, Vec::new()),
    };
    Ok(Row {
        instrument_key: key,
        source_ms: point.source,
        ltp: normalize::positive_paise(point.price.amount())?,
        bid,
        ask,
        bid_qty,
        ask_qty,
        volume: depth
            .and_then(|depth| depth.volume)
            .map_or(Ok(0), quantity)?,
        open_interest: point.open_interest.map(quantity).transpose()?,
        deeper_bids,
        session_vwap: depth
            .and_then(|depth| depth.vwap)
            .map(|vwap| normalize::positive_paise(vwap.amount()))
            .transpose()?,
        total_buy_qty: point.buy_quantity.map(quantity).transpose()?,
        total_sell_qty: point.sell_quantity.map(quantity).transpose()?,
    })
}

/// One point's archive row as compact JSON, serialized on its own so the feed
/// can render it before it takes the cache lock.
pub(in crate::runtime) fn render(key: &str, point: &Point) -> Result<String> {
    Ok(serde_json::to_string(&row(key, point)?)?)
}

/// The accepted rows of one frame and one purpose as one receipt. Compact JSON
/// joins rows with a bare comma, so the bytes match serializing the points in
/// place.
pub(in crate::runtime) fn envelope(
    purpose: Purpose,
    receipt: i64,
    rows: &[&str],
) -> Result<String> {
    let mut envelope = serde_json::to_string(&Frame {
        source: SOURCE,
        purpose: purpose.name(),
        received_ms: receipt,
        observations: [],
    })?;
    let close = envelope
        .strip_suffix("]}")
        .map(str::len)
        .ok_or("archive_feed_envelope_invalid")?;
    envelope.truncate(close);
    envelope.reserve(rows.iter().map(|row| row.len() + 1).sum::<usize>() + 2);
    for (index, row) in rows.iter().enumerate() {
        if index > 0 {
            envelope.push(',');
        }
        envelope.push_str(row);
    }
    envelope.push_str("]}");
    Ok(envelope)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::market_archive::normalize::capture_feed;
    use nivra_core::{
        execution::{BidLevel, Quote},
        finance::{Amount, Price},
        intraday::{Clock, Features, Receipt},
    };
    use nivra_store::market_archive::{FeedBidLevel, FeedPurpose};

    fn frame(purpose: Purpose, receipt: i64, points: &[(&str, &Point)]) -> Result<String> {
        let rows = points
            .iter()
            .map(|(key, point)| render(key, point))
            .collect::<Result<Vec<_>>>()?;
        let rows = rows.iter().map(String::as_str).collect::<Vec<_>>();
        envelope(purpose, receipt, &rows)
    }

    fn point(receipt: i64) -> Point {
        let price = |value: &str| Price::parse(value).unwrap();
        let clock = Clock::at(receipt - 1, receipt);
        let quote = Quote {
            bid: price("119.95"),
            ask: price("120.05"),
            bid_units: 650,
            deeper_bids: vec![
                BidLevel {
                    price: price("119.90"),
                    units: 400,
                },
                BidLevel {
                    price: price("119.85"),
                    units: 275,
                },
            ],
            ask_units: 325,
            source: receipt - 1,
            receipt,
        };
        Point {
            price: price("120.00"),
            source: receipt - 1,
            receipt,
            sequence: 7,
            last_trade: receipt - 10,
            prior_close: None,
            depth: Some(Features::reduce(Receipt {
                clock,
                vwap: Price::parse("118.5").ok(),
                volume: Some(1_000_000),
                buy_quantity: Some(10_000),
                sell_quantity: Some(8_000),
                touch: Some(quote),
                levels: Default::default(),
            })),
            open_interest: Some(4_250_000),
            buy_quantity: Some(10_000),
            sell_quantity: Some(8_000),
        }
    }

    #[test]
    fn a_pushed_frame_archives_its_touch_depth_and_open_interest() {
        let point = point(1_001);
        let points = [("NSE_FO|26000CE", &point), ("NSE_FO|26001CE", &point)];
        let raw = frame(Purpose::Held, 1_001, &points).unwrap();
        // Rows rendered apart from their envelope keep the bytes of one
        // in-place serialization.
        #[derive(Serialize)]
        struct InPlace<'a> {
            source: &'static str,
            purpose: &'static str,
            received_ms: i64,
            observations: Vec<Row<'a>>,
        }
        let in_place = InPlace {
            source: SOURCE,
            purpose: "held",
            received_ms: 1_001,
            observations: points
                .iter()
                .map(|(key, point)| row(key, point).unwrap())
                .collect(),
        };
        assert_eq!(raw, serde_json::to_string(&in_place).unwrap());
        let batch = capture_feed(&raw).unwrap();
        assert_eq!(batch.receipt.requested_ms, 1_001);
        assert_eq!(batch.receipt.received_ms, 1_001);
        assert_eq!(batch.receipt.body, raw.as_bytes());
        assert_eq!(batch.purpose, FeedPurpose::Held);
        let observation = &batch.observations[0];
        assert_eq!(observation.instrument_key, "NSE_FO|26000CE");
        assert_eq!(
            (observation.source_ms, observation.bid),
            (1_000, Some(11995))
        );
        assert_eq!(
            (observation.ask, observation.ask_qty),
            (Some(12005), Some(325))
        );
        assert_eq!(observation.volume, 1_000_000);
        assert_eq!(observation.open_interest, Some(4_250_000));
        assert_eq!(
            observation.deeper_bids,
            [
                FeedBidLevel {
                    price: 11990,
                    units: 400
                },
                FeedBidLevel {
                    price: 11985,
                    units: 275
                },
            ]
        );
        assert_eq!(
            (
                observation.replay.total_buy_qty,
                observation.replay.total_sell_qty
            ),
            (Some(10_000), Some(8_000))
        );
        assert_eq!(observation.replay.session_vwap, Some(11_850));
    }

    #[test]
    fn a_frame_with_an_impossible_clock_is_not_archived() {
        let mut point = point(1_001);
        point.source = point.receipt + 1;
        let raw = frame(Purpose::Held, 1_001, &[("NSE_FO|26000CE", &point)]).unwrap();
        assert!(capture_feed(&raw).is_err());
        // A REST-shaped envelope is not a pushed frame either.
        assert!(capture_feed(r#"{"source":"upstox-readonly-v1"}"#).is_err());
    }

    #[test]
    fn a_point_without_a_touch_keeps_its_price_and_open_interest() {
        let raw = frame(
            Purpose::Shortlist,
            1_001,
            &[
                ("NSE_FO|26000CE", &point(1_001)),
                (
                    "NSE_FO|26001CE",
                    &Point {
                        price: Price::parse("1.00").unwrap(),
                        source: 1_000,
                        receipt: 1_001,
                        sequence: 1,
                        last_trade: 0,
                        prior_close: None,
                        depth: None,
                        open_interest: None,
                        buy_quantity: None,
                        sell_quantity: None,
                    },
                ),
            ],
        )
        .unwrap();
        let batch = capture_feed(&raw).unwrap();
        assert_eq!(batch.observations.len(), 2);
        assert!(batch.observations[1].bid.is_none());
        assert!(batch.observations[1].deeper_bids.is_empty());
    }

    #[test]
    fn prices_round_to_paise() {
        let mut point = point(1_001);
        point.price = Price::try_from(Amount::parse("120.004").unwrap()).unwrap();
        let raw = frame(Purpose::Held, 1_001, &[("NSE_FO|26000CE", &point)]).unwrap();
        assert_eq!(capture_feed(&raw).unwrap().observations[0].ltp, 12000);
    }
}
