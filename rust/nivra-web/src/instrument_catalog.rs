//! Read-only instrument catalog data model shared between the BOD downloader
//! in `nivra-engine` and the dashboard API in `nivra-web`.

use crate::{Result, digest};
use nivra_core::finance::Amount;
use serde::{
    Deserialize, Serialize,
    de::{SeqAccess, Visitor},
};
use serde_json::{Value, json, value::RawValue};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Read},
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
/// its projected JSON serialized plus only the fields the dashboard filters,
/// pages and groups on.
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
    pub segment: Box<str>,
    pub kind: Option<&'static str>,
    pub underlying_key: Option<Box<str>>,
    pub underlying_symbol: Option<Box<str>>,
    pub expiry_ms: Option<i64>,
    pub strike: Option<Amount>,
    pub json: Box<RawValue>,
}

impl Row {
    pub fn value(&self) -> serde_json::Result<Value> {
        serde_json::from_str(self.json.get())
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

fn item(row: &Value, cash: &BTreeMap<String, &Value>, settings: &Settings) -> Option<Row> {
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
    let verified = cash.get(key).filter(|v| {
        row["instrument_type"] == "EQ"
            && row["segment"] == "NSE_EQ"
            && row["exchange"] == "NSE"
            && v["symbol"] == row["trading_symbol"]
            && row["lot_size"].as_u64() == Some(1)
            && decimal(&row["tick_size"])
                .and_then(|n| Amount::parse(&n).ok())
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
    let strike = decimal(&row["strike_price"]);
    let json = serde_json::value::to_raw_value(&json!({
        "instrument_key": key,
        "symbol": symbol,
        "segment": segment,
        "exchange": text(&row["exchange"]),
        "kind": kind,
        "instrument_type": text(&row["instrument_type"]),
        "underlying_key": underlying_key,
        "underlying_symbol": underlying_symbol,
        "expiry_ms": expiry_ms,
        "strike": strike,
        "lot_size": row["lot_size"].as_u64().filter(|n| *n > 0).map(|n| n.to_string()),
        "provider_tick": decimal(&row["tick_size"]),
        "tick": verified.map(|v| v["tick"].clone()),
        "tick_unit": verified.map(|v| v["tick_unit"].clone()),
        "cash_execution_verified": verified.is_some(),
        "margin": null,
        "margin_reason": "margin_snapshot_not_captured",
        "display_only": true
    }))
    .ok()?;
    Some(Row {
        instrument_key: key.into(),
        symbol: symbol.map(Into::into),
        segment: segment.into(),
        kind,
        underlying_key: underlying_key.map(Into::into),
        underlying_symbol: underlying_symbol.map(Into::into),
        expiry_ms,
        strike: strike.and_then(|n| Amount::parse(&n).ok()),
        json,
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
            let mut rows = BTreeMap::new();
            let mut duplicate = BTreeSet::new();
            let mut seen = 0;
            let mut rejected = 0;
            while let Some(raw) = seq.next_element::<Value>()? {
                seen += 1;
                if seen > self.settings.max_rows {
                    return Err(serde::de::Error::custom("instrument_display_row_limit"));
                }
                let Some(row) = item(&raw, &self.cash, self.settings) else {
                    rejected += 1;
                    continue;
                };
                let key = row.instrument_key.clone();
                if duplicate.contains(&key) {
                    rejected += 1;
                    continue;
                }
                if rows.remove(&key).is_some() {
                    duplicate.insert(key);
                    rejected += 2;
                } else {
                    rows.insert(key, row);
                }
            }
            Ok((rows.into_values().collect(), seen, rejected))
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
