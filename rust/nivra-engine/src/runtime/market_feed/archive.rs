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
