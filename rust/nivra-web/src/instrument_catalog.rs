//! Read-only instrument catalog data model shared between the BOD downloader
//! in `nivra-engine` and the dashboard API in `nivra-web`.

use crate::{Result, digest};
use nivra_core::finance::Amount;
use serde::{
    Deserialize, Serialize,
    de::{SeqAccess, Visitor},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    io::{self, Read},
    sync::Arc,
};

pub const DEFAULT_MAX_SOURCE_BYTES: u64 = 20_000_000;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    #[default]
    SessionNse,
    Complete,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub source: Source,
    pub max_source_bytes: u64,
    pub max_decoded_bytes: u64,
    pub max_rows: usize,
    pub max_text_bytes: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            source: Source::SessionNse,
            max_source_bytes: DEFAULT_MAX_SOURCE_BYTES,
            max_decoded_bytes: 100_000_000,
            max_rows: 300_000,
            max_text_bytes: 256,
        }
    }
}

impl Settings {
    pub fn validate(&self) -> crate::Result<()> {
        if self.max_source_bytes == 0
            || self.max_decoded_bytes == 0
            || self.max_rows == 0
            || self.max_text_bytes == 0
        {
            return Err("instrument_display_limits_invalid".into());
        }
        Ok(())
    }
}

/// The dashboard catalog: the validated cash universe and the display
/// projection the worker publishes for that same session and BOD.
pub struct Catalog {
    pub cash: Value,
    /// `None` while loading.
    pub display: Option<Display>,
}

/// `Err` carries the unavailable reason code.
pub type Display = std::result::Result<Projection, String>;

impl Catalog {
    pub fn new(cash: Value) -> Self {
        Self {
            cash,
            display: None,
        }
    }
}

/// Retained for the whole session beside ~86k BOD rows, so each row keeps
/// only the fields the dashboard filters, pages and groups on plus compact
/// typed display fields. The JSON view is rebuilt per pageable row instead of
/// storing a duplicate raw JSON string per row.
pub struct Projection {
    pub source: &'static str,
    pub received_at_ms: i64,
    pub bod_sha256: String,
    pub cash_source_hashes: Value,
    pub segments: BTreeMap<String, usize>,
    pub kinds: BTreeMap<String, usize>,
    pub rows_seen: usize,
    pub rejected_rows: usize,
    pub rows: Vec<Row>,
}

pub struct Row {
    pub instrument_key: Box<str>,
    pub symbol: Option<Box<str>>,
    pub segment: Arc<str>,
    pub kind: Option<&'static str>,
    pub underlying_key: Option<Arc<str>>,
    pub underlying_symbol: Option<Arc<str>>,
    pub expiry_ms: Option<i64>,
    pub strike: Option<Amount>,
    exchange: Option<Arc<str>>,
    instrument_type: Option<Arc<str>>,
    lot_size: Option<u64>,
    provider_tick: Option<Amount>,
    tick: Option<Arc<str>>,
    tick_unit: Option<Arc<str>>,
}

impl Row {
    pub fn value(&self) -> serde_json::Result<Value> {
        Ok(json!({
            "instrument_key": self.instrument_key.as_ref(),
            "symbol": self.symbol.as_deref(),
            "segment": self.segment.as_ref(),
            "exchange": self.exchange.as_deref(),
            "kind": self.kind,
            "instrument_type": self.instrument_type.as_deref(),
            "underlying_key": self.underlying_key.as_deref(),
            "underlying_symbol": self.underlying_symbol.as_deref(),
            "expiry_ms": self.expiry_ms,
            "strike": self.strike.map(|value| value.to_string()),
            "lot_size": self.lot_size.map(|value| value.to_string()),
            "provider_tick": self.provider_tick.map(|value| value.to_string()),
            "tick": self.tick.as_deref(),
            "tick_unit": self.tick_unit.as_deref(),
            "cash_execution_verified": self.kind == Some("cash"),
            "margin": null,
            "margin_reason": "margin_snapshot_not_captured",
            "display_only": true
        }))
    }
}

impl Projection {
    pub fn summary(&self) -> Value {
        json!({
            "source": self.source,
            "received_at_ms": self.received_at_ms,
            "source_hashes": {"bod_sha256": self.bod_sha256},
            "cash_source_hashes": self.cash_source_hashes,
            "segments": self.segments,
            "kinds": self.kinds,
            "rows_seen": self.rows_seen,
            "rejected_rows": self.rejected_rows,
            "total": self.rows.len(),
            "display_only": true,
            "quotes_available": false,
            "margin_available": false,
            "coverage_kind": "contract_metadata_only"
        })
    }
}

/// Interns strings repeated across rows (segments, underlyings, exchanges).
#[derive(Default)]
struct Interner(HashSet<Arc<str>>);

impl Interner {
    fn intern(&mut self, value: &str) -> Arc<str> {
        if let Some(existing) = self.0.get(value) {
            return Arc::clone(existing);
        }
        let value: Arc<str> = Arc::from(value);
        self.0.insert(Arc::clone(&value));
        value
    }

    fn optional(&mut self, value: Option<&str>) -> Option<Arc<str>> {
        value.map(|value| self.intern(value))
    }
}

fn text(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
}

fn decimal(value: &Value) -> Option<String> {
    if !value.is_number() {
        return None;
    }
    let value = Amount::parse(&value.to_string()).ok()?;
    (value >= Amount::ZERO).then(|| value.to_string())
}

fn item(
    row: &Value,
    cash: &BTreeMap<String, &Value>,
    settings: &Settings,
    strings: &mut Interner,
) -> Option<Row> {
    for field in [
        "instrument_key",
        "segment",
        "exchange",
        "trading_symbol",
        "instrument_type",
        "underlying_key",
        "underlying_symbol",
    ] {
        if row[field]
            .as_str()
            .is_some_and(|s| s.len() > settings.max_text_bytes)
        {
            return None;
        }
    }
    let key = text(&row["instrument_key"])?;
    let segment = text(&row["segment"])?;
    let (prefix, token) = key.split_once('|')?;
    if prefix != segment || token.is_empty() {
        return None;
    }
    let provider_tick = decimal(&row["tick_size"]).and_then(|n| Amount::parse(&n).ok());
    let verified = cash.get(key).filter(|v| {
        row["instrument_type"] == "EQ"
            && row["segment"] == "NSE_EQ"
            && row["exchange"] == "NSE"
            && v["symbol"] == row["trading_symbol"]
            && row["lot_size"].as_u64() == Some(1)
            && provider_tick
                .and_then(|n| n.checked_div(Amount::from_integer(100)).ok())
                .zip(v["tick"].as_str().and_then(|n| Amount::parse(n).ok()))
                .is_some_and(|(native, verified)| native == verified)
    });
    let kind = match row["instrument_type"].as_str() {
        Some("FUT") => Some("future"),
        Some("CE") => Some("call"),
        Some("PE") => Some("put"),
        Some("ETF") => Some("etf"),
        Some("INDEX") => Some("index"),
        Some("EQ") if verified.is_some() => Some("cash"),
        Some("EQ") => Some("equity"),
        _ => None,
    };
    let symbol = text(&row["trading_symbol"]);
    let underlying_key = text(&row["underlying_key"]);
    let underlying_symbol = text(&row["underlying_symbol"]);
    let expiry_ms = row["expiry"].as_i64().filter(|n| *n > 0);
    let strike = decimal(&row["strike_price"]).and_then(|n| Amount::parse(&n).ok());
    let segment = strings.intern(segment);
    let underlying_key = strings.optional(underlying_key);
    let underlying_symbol = strings.optional(underlying_symbol);
    let exchange = strings.optional(text(&row["exchange"]));
    let instrument_type = strings.optional(text(&row["instrument_type"]));
    let (tick, tick_unit) = match verified {
        Some(v) => (
            v["tick"].as_str().map(|value| strings.intern(value)),
            v["tick_unit"].as_str().map(|value| strings.intern(value)),
        ),
        None => (None, None),
    };
    Some(Row {
        instrument_key: key.into(),
        symbol: symbol.map(Into::into),
        segment,
        kind,
        underlying_key,
        underlying_symbol,
        expiry_ms,
        strike,
        exchange,
        instrument_type,
        lot_size: row["lot_size"].as_u64().filter(|n| *n > 0),
        provider_tick,
        tick,
        tick_unit,
    })
}

struct Decoded<R> {
    inner: R,
    bytes: u64,
    failed: bool,
}
impl<R: Read> Read for Decoded<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf).inspect_err(|_| self.failed = true)?;
        self.bytes += n as u64;
        Ok(n)
    }
}

pub fn project(
    bytes: &[u8],
    settings: &Settings,
    cash: &Value,
    received: i64,
    hash: &str,
    source: &'static str,
) -> Result<Projection> {
    settings.validate()?;
    struct Rows<'a> {
        settings: &'a Settings,
        cash: BTreeMap<String, &'a Value>,
    }
    impl<'de> Visitor<'de> for Rows<'_> {
        type Value = (Vec<Row>, usize, usize);
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("BOD instrument array")
        }
        fn visit_seq<A: SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let Rows { settings, cash } = self;
            let mut strings = Interner::default();
            let mut rows: Vec<Row> = Vec::new();
            let mut seen = 0;
            let mut rejected = 0;
            while let Some(raw) = seq.next_element::<Value>()? {
                seen += 1;
                if seen > settings.max_rows {
                    return Err(serde::de::Error::custom("instrument_display_row_limit"));
                }
                match item(&raw, &cash, settings, &mut strings) {
                    Some(row) => rows.push(row),
                    None => rejected += 1,
                }
            }
            // Sort once and reject every row whose instrument key repeats,
            // without a second keyed map copying every key.
            rows.sort_by(|a, b| a.instrument_key.cmp(&b.instrument_key));
            let mut write = 0;
            let mut read = 0;
            while read < rows.len() {
                let start = read;
                while read < rows.len() && rows[read].instrument_key == rows[start].instrument_key {
                    read += 1;
                }
                if read - start == 1 {
                    if write != start {
                        rows.swap(write, start);
                    }
                    write += 1;
                } else {
                    rejected += read - start;
                }
            }
            rows.truncate(write);
            rows.shrink_to_fit();
            Ok((rows, seen, rejected))
        }
    }
    if digest(bytes) != hash {
        return Err("instrument_display_source_hash".into());
    }
    if bytes.len() as u64 > settings.max_source_bytes {
        return Err("instrument_display_source_limit".into());
    }
    let cash_source_hashes = cash["source_hashes"].clone();
    let cash = cash["items"]
        .as_array()
        .ok_or("instrument_display_cash_catalog_invalid")?
        .iter()
        .filter_map(|row| Some((row["instrument_key"].as_str()?.to_owned(), row)))
        .collect();
    let mut decoded = Decoded {
        inner: flate2::read::MultiGzDecoder::new(bytes)
            .take(settings.max_decoded_bytes.saturating_add(1)),
        bytes: 0,
        failed: false,
    };
    let parsed = {
        let mut input = io::BufReader::new(&mut decoded);
        let mut de = serde_json::Deserializer::from_reader(&mut input);
        let parsed = serde::de::Deserializer::deserialize_seq(&mut de, Rows { settings, cash })
            .and_then(|rows| de.end().map(|()| rows));
        let _ = io::copy(&mut input, &mut io::sink());
        parsed
    };
    if decoded.failed {
        return Err("instrument_display_gzip_invalid".into());
    }
    if decoded.bytes > settings.max_decoded_bytes {
        return Err("instrument_display_decoded_limit".into());
    }
    let (rows, seen, rejected) = parsed.map_err(|error| {
        if error
            .to_string()
            .starts_with("instrument_display_row_limit")
        {
            "instrument_display_row_limit"
        } else {
            "instrument_display_json_invalid"
        }
    })?;
    let mut segments = BTreeMap::<String, usize>::new();
    let mut kinds = BTreeMap::<String, usize>::new();
    for row in &rows {
        *segments.entry(row.segment.to_string()).or_default() += 1;
        *kinds
            .entry(row.kind.unwrap_or("unknown").to_owned())
            .or_default() += 1;
    }
    Ok(Projection {
        source,
        received_at_ms: received,
        bod_sha256: hash.to_owned(),
        cash_source_hashes,
        segments,
        kinds,
        rows_seen: seen,
        rejected_rows: rejected,
        rows,
    })
}
