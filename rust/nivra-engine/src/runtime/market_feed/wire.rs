use nivra_core::{
    execution::{BidLevel, Quote},
    finance::Price,
    intraday::{Clock, Features, Levels, Receipt, integral_quantity},
};
use prost::Message;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;

/// Parse an `f64` price via a stack buffer, avoiding a per-tick heap `String`
/// while producing the exact decimal representation `Display` prints.
fn parse_f64_price(value: f64) -> Option<Price> {
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    let mut buf = [0u8; 48];
    let mut cursor = std::io::Cursor::new(&mut buf[..]);
    write!(cursor, "{value}").ok()?;
    let len = cursor.position() as usize;
    let text = std::str::from_utf8(&buf[..len]).ok()?;
    Price::parse(text).ok()
}

// Wire tags copied from the adjacent reviewed provider proto. Unknown fields
// are skipped. A feed key is the identity; the wire carries no stock symbol.
#[derive(Clone, PartialEq, Message)]
pub(super) struct Ltpc {
    #[prost(double, tag = "1")]
    pub(super) ltp: f64,
    #[prost(int64, tag = "2")]
    pub(super) ltt: i64,
    #[prost(int64, tag = "3")]
    pub(super) ltq: i64,
    #[prost(double, tag = "4")]
    pub(super) cp: f64,
}
#[derive(Clone, PartialEq, Message)]
pub(super) struct Feed {
    #[prost(oneof = "FeedKind", tags = "1, 2, 3")]
    pub(super) kind: Option<FeedKind>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub(super) enum FeedKind {
    #[prost(message, tag = "1")]
    Ltpc(Ltpc),
    #[prost(message, tag = "2")]
    Full(FullFeed),
    #[prost(message, tag = "3")]
    FirstLevel(FirstLevel),
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct FullFeed {
    // IndexFullFeed (tag 2) carries no executable depth.
    #[prost(message, optional, tag = "1")]
    pub(super) market: Option<MarketFullFeed>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct MarketFullFeed {
    #[prost(message, optional, tag = "1")]
    pub(super) ltpc: Option<Ltpc>,
    #[prost(message, optional, tag = "2")]
    pub(super) levels: Option<MarketLevel>,
    #[prost(double, tag = "5")]
    pub(super) atp: f64,
    #[prost(int64, tag = "6")]
    pub(super) vtt: i64,
    #[prost(double, tag = "7")]
    pub(super) oi: f64,
    #[prost(double, tag = "9")]
    pub(super) tbq: f64,
    #[prost(double, tag = "10")]
    pub(super) tsq: f64,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct MarketLevel {
    #[prost(message, repeated, tag = "1")]
    pub(super) levels: Vec<BookLevel>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct FirstLevel {
    #[prost(message, optional, tag = "1")]
    ltpc: Option<Ltpc>,
    #[prost(message, optional, tag = "2")]
    depth: Option<BookLevel>,
    #[prost(int64, tag = "4")]
    vtt: i64,
    #[prost(double, tag = "5")]
    oi: f64,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct BookLevel {
    #[prost(int64, tag = "1")]
    pub(super) bid_units: i64,
    #[prost(double, tag = "2")]
    pub(super) bid: f64,
    #[prost(int64, tag = "3")]
    pub(super) ask_units: i64,
    #[prost(double, tag = "4")]
    pub(super) ask: f64,
}

impl BookLevel {
    /// The frame's printed prices as exact decimals, so the archived level and
    /// the executable touch read the same value.
    fn levels(&self) -> Levels {
        let level = |price: f64, units: i64| {
            let units: u64 = units.try_into().ok()?;
            Some((parse_f64_price(price)?, units))
        };
        Levels {
            bid: level(self.bid, self.bid_units),
            ask: level(self.ask, self.ask_units),
        }
    }

    fn quote(&self, clock: Clock) -> Option<Quote> {
        Some(Quote {
            bid: parse_f64_price(self.bid)?,
            ask: parse_f64_price(self.ask)?,
            bid_units: self.bid_units.try_into().ok()?,
            deeper_bids: Vec::new(),
            ask_units: self.ask_units.try_into().ok()?,
            source: clock.source,
            receipt: clock.receipt,
        })
    }
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct Response {
    #[prost(int32, tag = "1")]
    pub(super) kind: i32,
    #[prost(btree_map = "string, message", tag = "2")]
    pub(super) feeds: BTreeMap<String, Feed>,
    #[prost(int64, tag = "3")]
    pub(super) current_ts: i64,
    /// The provider's own view of each segment. Carried as a raw code so an
    /// unknown one is reported as unknown, never as the default enum variant.
    #[prost(message, optional, tag = "4")]
    pub(super) market_info: Option<MarketInfo>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct MarketInfo {
    #[prost(btree_map = "string, int32", tag = "1")]
    pub(super) segment_status: BTreeMap<String, i32>,
}

/// The continuous-session phases the provider reports per segment. A phase is
/// a point-in-time provider claim about a running session, not exchange
/// calendar evidence: it never adds, removes or moves a holiday.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::runtime) enum SegmentPhase {
    PreOpenStart,
    PreOpenEnd,
    NormalOpen,
    NormalClose,
    ClosingStart,
    ClosingEnd,
}

impl SegmentPhase {
    fn from_code(code: i32) -> Option<Self> {
        match code {
            0 => Some(Self::PreOpenStart),
            1 => Some(Self::PreOpenEnd),
            2 => Some(Self::NormalOpen),
            3 => Some(Self::NormalClose),
            4 => Some(Self::ClosingStart),
            5 => Some(Self::ClosingEnd),
            _ => None,
        }
    }

    pub(in crate::runtime) fn as_str(self) -> &'static str {
        match self {
            Self::PreOpenStart => "pre_open_start",
            Self::PreOpenEnd => "pre_open_end",
            Self::NormalOpen => "normal_open",
            Self::NormalClose => "normal_close",
            Self::ClosingStart => "closing_start",
            Self::ClosingEnd => "closing_end",
        }
    }
}

/// One segment-status frame: what the provider said and when this process read
/// it. Codes outside the reviewed set are dropped, so `segments` holds only
/// phases this build can name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::runtime) struct MarketStatus {
    pub segments: BTreeMap<String, SegmentPhase>,
    /// The frame's own source time.
    pub source: i64,
    pub receipt: i64,
}
#[derive(Clone)]
pub(in crate::runtime) struct Point {
    pub price: Price,
    pub source: i64,
    pub receipt: i64,
    /// Arrival order inside one receipt millisecond. The socket worker stamps
    /// it on the frame it read; nothing invents one.
    pub sequence: u64,
    pub last_trade: i64,
    pub prior_close: Option<Price>,
    pub depth: Option<Features>,
    /// Open interest from the same Full frame as `depth`.
    pub open_interest: Option<u64>,
    /// Total buy and sell quantity from the same Full frame, kept so a pushed
    /// archive receipt carries the fields a REST row reports.
    pub buy_quantity: Option<u64>,
    pub sell_quantity: Option<u64>,
}
impl Point {
    /// This point's typed clocks, for the one ordering rule every sample and
    /// cache uses.
    pub(in crate::runtime) fn clock(&self) -> Clock {
        Clock {
            source: self.source,
            receipt: self.receipt,
            sequence: self.sequence,
        }
    }
}
/// Decoded frame: accepted points plus instruments skipped for an invalid LTPC.
/// One bad instrument (e.g. no trade yet at the open) never rejects the frame.
pub(super) struct Decoded {
    pub(super) points: BTreeMap<String, Point>,
    pub(super) invalid: u64,
    /// The segment phases this frame reported. A data frame usually carries
    /// none; a market-info frame carries only these.
    pub(super) market_status: Option<MarketStatus>,
}
impl Decoded {
    /// Stamp the frame's arrival order on every clock it carries. Both clocks
    /// have millisecond resolution, so two frames can share them, and the
    /// sequence is what keeps their updates apart.
    pub(super) fn sequenced(mut self, sequence: u64) -> Self {
        for point in self.points.values_mut() {
            point.sequence = sequence;
            if let Some(depth) = &mut point.depth {
                depth.clock.sequence = sequence;
            }
        }
        self
    }
}
pub(super) fn decode(
    bytes: &[u8],
    receipt: i64,
    skew_ms: i64,
    allowed: &BTreeSet<String>,
) -> std::result::Result<Decoded, &'static str> {
    let limit = receipt.saturating_add(skew_ms);
    if bytes.len() > 1_000_000 {
        return Err("feed_message_too_large");
    }
    let response = Response::decode(bytes).map_err(|_| "feed_protobuf_invalid")?;
    if !matches!(response.kind, 0..=2) {
        return Err("feed_message_type_invalid");
    }
    // A status frame is judged by its own source time. An unusable stamp is
    // dropped rather than trusted: an unreadable status is no status, and it
    // must not fail a connection that is otherwise healthy.
    let market_status = response.market_info.as_ref().and_then(|info| {
        (response.current_ts > 0 && response.current_ts <= limit).then(|| MarketStatus {
            segments: info
                .segment_status
                .iter()
                .filter_map(|(segment, code)| {
                    SegmentPhase::from_code(*code).map(|phase| (segment.clone(), phase))
                })
                .collect(),
            source: response.current_ts,
            receipt,
        })
    });
    if response.kind == 2 {
        return Ok(Decoded {
            points: BTreeMap::new(),
            invalid: 0,
            market_status,
        });
    }
    if response.current_ts <= 0 || response.current_ts > limit {
        return Err("feed_source_time_invalid");
    }
    let mut points = BTreeMap::new();
    let mut invalid = 0u64;
    for (key, feed) in response.feeds {
        if !allowed.contains(&key) {
            continue;
        }
        let clock = Clock {
            source: response.current_ts,
            receipt,
            sequence: 0,
        };
        let (ltpc, depth, oi, buy_quantity, sell_quantity) = match feed.kind {
            Some(FeedKind::Ltpc(ltpc)) => (Some(ltpc), None, None, None, None),
            Some(FeedKind::Full(FullFeed {
                market: Some(market),
            })) => {
                let book = market
                    .levels
                    .as_ref()
                    .map_or(&[][..], |book| book.levels.as_slice());
                let level = book.first();
                let touch = level.and_then(|level| level.quote(clock)).map(|mut quote| {
                    quote.deeper_bids = book
                        .iter()
                        .skip(1)
                        .take(4)
                        .filter_map(|level| {
                            let price = parse_f64_price(level.bid)?;
                            let units = u64::try_from(level.bid_units).ok()?;
                            (units > 0 && price <= quote.bid).then_some(BidLevel { price, units })
                        })
                        .collect();
                    quote
                        .deeper_bids
                        .sort_by_key(|level| std::cmp::Reverse(level.price));
                    quote
                });
                let buy_quantity = integral_quantity(market.tbq);
                let sell_quantity = integral_quantity(market.tsq);
                (
                    market.ltpc,
                    Some(Receipt {
                        clock,
                        // The provider average price, parsed exactly from the
                        // decimal the frame printed.
                        vwap: parse_f64_price(market.atp),
                        volume: market.vtt.try_into().ok(),
                        buy_quantity,
                        sell_quantity,
                        touch,
                        levels: level.map(BookLevel::levels).unwrap_or_default(),
                    }),
                    Some(market.oi),
                    buy_quantity,
                    sell_quantity,
                )
            }
            Some(FeedKind::FirstLevel(level)) => (
                level.ltpc,
                Some(Receipt {
                    clock,
                    vwap: None,
                    volume: level.vtt.try_into().ok(),
                    buy_quantity: None,
                    sell_quantity: None,
                    touch: level.depth.as_ref().and_then(|level| level.quote(clock)),
                    levels: level
                        .depth
                        .as_ref()
                        .map(BookLevel::levels)
                        .unwrap_or_default(),
                }),
                Some(level.oi),
                None,
                None,
            ),
            _ => continue,
        };
        let Some(ltpc) = ltpc else {
            invalid += 1;
            continue;
        };
        if !ltpc.ltp.is_finite()
            || ltpc.ltp <= 0.0
            || ltpc.ltt < 0
            || ltpc.ltt > limit
            || ltpc.ltq < 0
        {
            invalid += 1;
            continue;
        }
        let Some(price) = parse_f64_price(ltpc.ltp) else {
            invalid += 1;
            continue;
        };
        let prior_close = parse_f64_price(ltpc.cp);
        points.insert(
            key,
            Point {
                price,
                // Never let a skewed source time sit ahead of its own receipt.
                source: response.current_ts.min(receipt),
                receipt,
                sequence: 0,
                last_trade: ltpc.ltt,
                prior_close,
                depth: depth
                    .filter(|_| clock.source <= clock.receipt)
                    .map(Features::reduce),
                open_interest: oi
                    .filter(|oi| oi.is_finite() && *oi >= 0.0 && oi.fract() == 0.0)
                    .map(|oi| oi as u64),
                buy_quantity,
                sell_quantity,
            },
        );
    }
    Ok(Decoded {
        points,
        invalid,
        market_status,
    })
}

#[cfg(test)]
pub(in crate::runtime) mod tests {
    use super::*;

    /// A decoded Full frame for one option: 119.95 x 120.05, 650 x 325 units,
    /// open interest 4,250,000, source one millisecond before `receipt`.
    pub(in crate::runtime) fn option_point(receipt: i64) -> Point {
        let key = "NSE_FO|26000CE";
        decode(
            &option_frame(key, receipt - 1, 119.95, 120.05),
            receipt,
            0,
            &BTreeSet::from([key.to_owned()]),
        )
        .unwrap()
        .points
        .remove(key)
        .unwrap()
    }

    /// One Full frame for a single option touch, at an explicit source time.
    pub(in crate::runtime) fn option_frame(key: &str, source: i64, bid: f64, ask: f64) -> Vec<u8> {
        Response {
            kind: 1,
            current_ts: source,
            feeds: BTreeMap::from([(
                key.to_owned(),
                Feed {
                    kind: Some(FeedKind::Full(FullFeed {
                        market: Some(MarketFullFeed {
                            ltpc: Some(Ltpc {
                                ltp: 120.0,
                                ltt: source - 10,
                                ltq: 65,
                                cp: 110.0,
                            }),
                            levels: Some(MarketLevel {
                                levels: vec![BookLevel {
                                    bid_units: 650,
                                    bid,
                                    ask_units: 325,
                                    ask,
                                }],
                            }),
                            atp: 118.0,
                            vtt: 1_000_000,
                            oi: 4_250_000.0,
                            tbq: 10_000.0,
                            tsq: 8_000.0,
                        }),
                    })),
                },
            )]),
            market_info: None,
        }
        .encode_to_vec()
    }

    #[test]
    fn a_pushed_option_frame_carries_its_open_interest_to_the_sample() {
        let key = "NSE_FO|26000CE";
        let point = option_point(1_001);
        assert_eq!(point.open_interest, Some(4_250_000));
        let instrument = nivra_core::execution::Instrument {
            etf: false,
            key: key.into(),
            symbol: "NIFTY 26000 CE".into(),
            series: "CE".into(),
            tick: Price::parse("0.05").unwrap(),
        };
        let mut sample = nivra_core::execution::Sample::default();
        assert!(super::super::observe_depth(&mut sample, &instrument, &point).unwrap());
        assert_eq!(sample.open_interest, Some(4_250_000));
        let quote = sample.executable.unwrap();
        assert_eq!((quote.bid_units, quote.ask_units), (650, 325));
        assert_eq!((quote.source, quote.receipt), (1_000, 1_001));
    }
}
