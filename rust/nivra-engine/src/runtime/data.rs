use super::*;

use super::{Fail, failure_code};
use nivra_core::{
    execution::BidLevel,
    finance::{Amount, Price},
};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
const KEY: &str = "NSE_EQ|INF204KB14I2";
pub(super) const HISTORY_RESPONSE_BYTES: u64 = 20_000_000;
#[derive(Debug)]
pub(super) struct RateLimited {
    pub retry_at_ms: Option<i64>,
    pub provider_response: bool,
}
pub(super) const RATE_LIMITED: &str = "http_429_rate_limited";
pub(super) const RATE_LIMIT_COOLDOWN: &str = "history_rate_limit_cooldown";
impl fmt::Display for RateLimited {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.provider_response {
            RATE_LIMITED
        } else {
            RATE_LIMIT_COOLDOWN
        })
    }
}
impl std::error::Error for RateLimited {}

fn retry_after(value: &str, now: i64) -> Option<i64> {
    let value = value.trim();
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        let seconds = value.parse::<i64>().unwrap_or(i64::MAX);
        return Some(now.saturating_add(seconds.saturating_mul(1000)));
    }
    DateTime::parse_from_rfc2822(value)
        .ok()
        .map(|date| date.timestamp_millis().max(now))
}

pub struct Client(ureq::Agent);
impl Client {
    pub fn new(settings: &MarketDataTransportSettings) -> Result<Self> {
        Ok(Self(
            ureq::Agent::config_builder()
                .timeout_global(Some(Duration::from_millis(settings.http_timeout_ms)))
                .max_redirects(0)
                .build()
                .into(),
        ))
    }
    pub(super) fn get(&self, url: &str, token: Option<&str>, max: u64) -> Result<String> {
        let mut req = self.0.get(url).header("Accept", "application/json").header(
            "User-Agent",
            concat!("Nivra-paper/", env!("CARGO_PKG_VERSION")),
        );
        if let Some(t) = token {
            req = req.header("Authorization", format!("Bearer {t}"));
        }
        let mut response = match req.config().http_status_as_error(false).build().call() {
            Ok(response) => response,
            Err(error) => return Err(Fail::new(http_failure_code(&error)).into()),
        };
        let status = response.status();
        if status.as_u16() == 429 {
            let now = millis();
            let retry_at_ms = response
                .headers()
                .get("Retry-After")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| retry_after(value, now));
            return Err(RateLimited {
                retry_at_ms,
                provider_response: true,
            }
            .into());
        }
        if status.is_client_error() || status.is_server_error() {
            return Err(
                Fail::new(http_failure_code(&ureq::Error::StatusCode(status.as_u16()))).into(),
            );
        }
        let mut bytes = vec![];
        response
            .body_mut()
            .as_reader()
            .take(max + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| Fail::new("read_only_http_failed"))?;
        if bytes.len() as u64 > max {
            return Err(Fail::new("response_too_large").into());
        }
        String::from_utf8(bytes).map_err(|_| Fail::new("response_not_utf8").into())
    }
    pub(super) fn bytes(&self, url: &str, max: u64) -> Result<Vec<u8>> {
        let mut response = self
            .0
            .get(url)
            .header("User-Agent", "Mozilla/5.0 Nivra-paper")
            .call()
            .map_err(|_| "metadata_http")?;
        let mut out = Vec::new();
        response
            .body_mut()
            .as_reader()
            .take(max + 1)
            .read_to_end(&mut out)?;
        if out.len() as u64 > max {
            return Err("metadata_size".into());
        }
        Ok(out)
    }
    /// Read-only historical candles; quota and credential ownership match quotes.
    pub(super) fn historical(
        &self,
        c: &Config,
        key: &str,
        unit: &str,
        from: NaiveDate,
        to: NaiveDate,
    ) -> Result<(i64, i64, String)> {
        let url = historical_url(&c.quote_keys, key, unit, from, to)?;
        let token = application_token(c)?;
        reserve_history(c, millis())?;
        let requested = millis();
        let body = self.get(&url, Some(&token), HISTORY_RESPONSE_BYTES)?;
        // Sample once after the complete response; retain this original receipt.
        let received = millis();
        Ok((requested, received, body))
    }
    pub fn quote(&self, c: &Config) -> Result<(i64, i64, String)> {
        self.quotes(c, &[KEY])
    }
    pub fn quotes(&self, c: &Config, keys: &[&str]) -> Result<(i64, i64, String)> {
        if !valid_quote_keys(keys, &c.quote_keys) {
            return Err(Fail::new("quote_keys").into());
        }
        // Validate the token before consuming a shared-journal reservation.
        let token = application_token(c)?;
        reserve(c, millis())?;
        let requested = millis();
        let encoded = keys
            .iter()
            .map(|key| encode_key_path(key))
            .collect::<Vec<_>>()
            .join(",");
        let body = self.get(
            &format!("https://api.upstox.com/v2/market-quote/quotes?instrument_key={encoded}"),
            Some(&token),
            2_000_000,
        )?;
        // Canonical receipt, sampled once after complete response; never refreshed.
        let received = millis();
        Ok((requested, received, body))
    }
}
pub(super) fn application_token(c: &Config) -> Result<String> {
    match private(&c.token_file) {
        Ok(raw) => parse_analytics_token(&raw).map_err(|code| Fail::new(code).into()),
        Err(error) => {
            let code = if failure_code(error.as_ref()) == "private_file_required" {
                "private_file_required"
            } else {
                "token_file_unreadable"
            };
            Err(Fail::new(code).into())
        }
    }
}
/// Only the two interval-1 series used by history-download are admitted.
/// Availability, inclusive end date and maximum windows are documented at
/// https://upstox.com/developer/api-documentation/v3/get-historical-candle-data/.
/// A one-month minute window and decade daily window are provider ceilings;
/// the downloader may choose smaller windows.
pub(super) fn historical_url(
    keys: &QuoteKeySettings,
    key: &str,
    unit: &str,
    from: NaiveDate,
    to: NaiveDate,
) -> Result<String> {
    if !valid_quote_keys(&[key], keys) {
        return Err(Fail::new("history_instrument_key").into());
    }
    let (first, months) = match unit {
        "minutes" => (NaiveDate::from_ymd_opt(2022, 1, 1).unwrap(), 1),
        "days" => (NaiveDate::from_ymd_opt(2000, 1, 1).unwrap(), 120),
        _ => return Err(Fail::new("history_unit").into()),
    };
    let limit = from.checked_add_months(chrono::Months::new(months));
    if from < first || to < from || limit.is_none_or(|limit| to > limit) {
        return Err(Fail::new("history_date_range").into());
    }
    Ok(format!(
        "https://api.upstox.com/v3/historical-candle/{}/{unit}/1/{to}/{from}",
        encode_key_path(key)
    ))
}
/// Percent-encode the whole instrument key for use as one URL path segment.
/// Upstox keys contain `|` and, for index keys, spaces (`Nifty 50`).
pub(super) fn encode_key_path(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    for byte in key.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}
fn valid_quote_keys(keys: &[&str], settings: &QuoteKeySettings) -> bool {
    !keys.is_empty()
        && keys.len() <= settings.max_keys
        && keys.iter().all(|key| settings.admits(key))
}
/// Accept a raw token or `UPSTOX_ANALYTICS_TOKEN=<token>`. Optional `export ` prefix,
/// surrounding whitespace/newlines, comments and quotes. JWT claims are not parsed.
/// Errors are static codes and never include the token.
pub(super) fn parse_analytics_token(raw: &str) -> std::result::Result<String, &'static str> {
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let lines: Vec<&str> = raw
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    if lines.len() != 1 {
        return Err("credential_format");
    }
    let mut line = lines[0];
    if let Some(rest) = line.strip_prefix("export")
        && (rest.starts_with(' ') || rest.starts_with('\t'))
    {
        let rest = rest.trim_start();
        if rest.starts_with("UPSTOX_ANALYTICS_TOKEN") {
            line = rest;
        }
    }
    let value = if let Some(rest) = line.strip_prefix("UPSTOX_ANALYTICS_TOKEN") {
        let rest = rest.trim_start();
        let rest = rest.strip_prefix('=').ok_or("credential_format")?;
        rest.trim()
    } else if looks_like_env_assignment(line) {
        return Err("credential_format");
    } else {
        line
    };
    let token = unquote(value)?;
    if token.is_empty()
        || token.len() > 16384
        || !token
            .bytes()
            .all(|b| b.is_ascii_graphic() && !b"\"'$`\\".contains(&b))
    {
        return Err("credential_format");
    }
    Ok(token.to_owned())
}
fn unquote(value: &str) -> std::result::Result<&str, &'static str> {
    let Some(first) = value.as_bytes().first().copied() else {
        return Ok(value);
    };
    if first == b'"' || first == b'\'' {
        if value.len() < 2 || value.as_bytes()[value.len() - 1] != first {
            return Err("credential_format");
        }
        return Ok(&value[1..value.len() - 1]);
    }
    Ok(value)
}
fn looks_like_env_assignment(line: &str) -> bool {
    let Some((key, _)) = line.split_once('=') else {
        return false;
    };
    let key = key.trim();
    !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}
pub(super) fn http_failure_code(error: &ureq::Error) -> String {
    match error {
        ureq::Error::StatusCode(401) => "http_401_unauthorized".into(),
        ureq::Error::StatusCode(403) => "http_403_forbidden".into(),
        ureq::Error::StatusCode(429) => RATE_LIMITED.into(),
        ureq::Error::StatusCode(code) => format!("http_{code}"),
        ureq::Error::Timeout(_) => "http_timeout".into(),
        _ => "read_only_http_failed".into(),
    }
}
pub fn verify_journal(c: &Config) -> Result<()> {
    let m = fs::symlink_metadata(&c.read_journal)
        .map_err(|_| Fail::new("original_read_journal_changed"))?;
    if !m.is_file() || m.dev() != c.read_journal_device || m.ino() != c.read_journal_inode {
        return Err(Fail::new("original_read_journal_changed").into());
    }
    let db = Connection::open_with_flags(&c.read_journal, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|_| Fail::new("read_journal_unreadable"))?;
    let count: i64 = db
        .query_row(
            "SELECT count(*) FROM read_requests WHERE scope=?",
            [&c.read_scope],
            |r| r.get(0),
        )
        .map_err(|_| Fail::new("read_journal_unreadable"))?;
    nivra_store::journal::reopen_market_reads(
        &db,
        &c.read_scope,
        nivra_store::journal::LEGACY_READ_CAPS,
        nivra_store::journal::JournalSource::Original { high_water: count },
    )
    .map_err(|error| Fail::new(error.to_string()))?;
    Ok(())
}
pub(super) fn reserve(c: &Config, now: i64) -> Result<()> {
    reserve_with_history_headroom(c, now, [0; 3])
}

fn reserve_history(c: &Config, now: i64) -> Result<()> {
    reserve_with_history_headroom(
        c,
        now,
        [
            c.history_download.reserve_second_reads,
            c.history_download.reserve_minute_reads,
            c.history_download.reserve_half_hour_reads,
        ],
    )
}

/// Local read caps per window (seconds, requests) for this application's own
/// journal scope. https://upstox.com/developer/api-documentation/rate-limiting/
/// lists historical candles under Other Standard APIs at 50/s, 500/min and
/// 2000/30min, enforced per API and per user, and warns that exceeding them may
/// suspend access. Every read in the scope counts here, whichever API it uses, so
/// 90% of each published limit stays below every single API's own limit.
pub(crate) const READ_QUOTA_CAPS: [(f64, u32); 3] = [(1., 45), (60., 450), (1800., 1800)];

fn reserve_with_history_headroom(c: &Config, now: i64, headroom: [u32; 3]) -> Result<()> {
    // Existing account journal only. Missing file is never created. Failed HTTP
    // still consumes the reservation; windows expire (1s/60s/1800s). There is no
    // 401 latch and no quota reset.
    let meta = fs::symlink_metadata(&c.read_journal)
        .map_err(|_| Fail::new("original_read_journal_changed"))?;
    if !meta.is_file() || meta.dev() != c.read_journal_device || meta.ino() != c.read_journal_inode
    {
        return Err(Fail::new("original_read_journal_changed").into());
    }
    let mut db = Connection::open_with_flags(&c.read_journal, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|_| Fail::new("read_journal_unreadable"))?;
    db.busy_timeout(Duration::from_millis(
        c.storage.read_journal_busy_timeout_ms,
    ))
    .map_err(|_| Fail::new("read_journal_unreadable"))?;
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|_| Fail::new("read_journal_unreadable"))?;
    let time = now as f64 / 1000.;
    let latest: Option<f64> = tx
        .query_row(
            "SELECT MAX(at) FROM read_requests WHERE scope=?",
            [&c.read_scope],
            |r| r.get(0),
        )
        .map_err(|_| Fail::new("read_journal_unreadable"))?;
    if latest.is_some_and(|t| t > time) {
        return Err(Fail::new("read_clock_backwards").into());
    }
    for ((seconds, cap), reserved) in READ_QUOTA_CAPS.into_iter().zip(headroom) {
        let n: i64 = tx
            .query_row(
                "SELECT count(*) FROM read_requests WHERE scope=? AND at>?",
                rusqlite::params![c.read_scope, time - seconds],
                |r| r.get(0),
            )
            .map_err(|_| Fail::new("read_journal_unreadable"))?;
        let limit = i64::from(cap) - i64::from(reserved);
        if n >= limit {
            let code = match seconds as i64 {
                1 => "read_quota_wait_per_second",
                60 => "read_quota_wait_per_minute",
                _ => "read_quota_wait_per_half_hour",
            };
            return Err(Fail::new(code).into());
        }
    }
    // Preserve historical rows, including failed reservations.
    tx.execute(
        "INSERT INTO read_requests(scope,at) VALUES(?,?)",
        rusqlite::params![c.read_scope, time],
    )
    .map_err(|_| Fail::new("read_journal_unreadable"))?;
    tx.commit()
        .map_err(|_| Fail::new("read_journal_unreadable"))?;
    Ok(())
}
pub fn parse(raw: &str, receipt: i64) -> Result<Quote> {
    let body: serde_json::Value = serde_json::from_str(raw)?;
    if body["status"] != "success" {
        return Err("quote_status".into());
    }
    let rows = body["data"].as_object().ok_or("quote_data")?;
    if rows.len() != 1 {
        return Err("quote_count".into());
    }
    let r = rows.values().next().ok_or("quote_missing")?;
    parse_row(r, receipt, KEY, "NIFTYBEES", Price::parse("0.01")?)
}
pub(super) fn quote_source(r: &serde_json::Value) -> Result<i64> {
    let source = if let Some(s) = r["timestamp"].as_str() {
        if s.contains('T') {
            DateTime::parse_from_rfc3339(s)?.timestamp_millis()
        } else {
            s.parse()?
        }
    } else {
        r["timestamp"].as_i64().ok_or("quote_time")?
    };
    Ok(source)
}
pub(super) fn parse_row(
    r: &serde_json::Value,
    receipt: i64,
    key: &str,
    _symbol: &str,
    tick: Price,
) -> Result<Quote> {
    if r["instrument_token"] != key {
        return Err("quote_identity".into());
    }
    let source = quote_source(r)?;
    // The provider's own clock cannot run ahead of the receipt this process
    // sampled after the complete response. The typed archive drops such a row,
    // so keeping it here would let a decision replay cannot reproduce.
    if source > receipt {
        return Err("quote_source_after_receipt".into());
    }
    let mut bids = depth_levels(r, "buy")?;
    bids.sort_by_key(|level| std::cmp::Reverse(level.price));
    let mut bids = bids.into_iter();
    let BidLevel {
        price: bid,
        units: bid_units,
    } = bids.next().ok_or("empty_depth")?;
    let (ask, ask_units) = quote_depth(r, "sell")?.ok_or("empty_depth")?;
    if bid > ask {
        return Err("crossed_depth".into());
    }
    let grid = nivra_core::finance::CashOrderGrid::new(1, tick)?;
    grid.validate(1, bid)?;
    grid.validate(1, ask)?;
    let deeper_bids = bids
        .take(4)
        .map(|level| {
            grid.validate(1, level.price)?;
            Ok(level)
        })
        .collect::<Result<_>>()?;
    Ok(Quote {
        bid,
        ask,
        bid_units,
        deeper_bids,
        ask_units,
        source,
        receipt,
    })
}
/// Parse the best priced level, preserving an empty side as missing data.
pub(super) fn quote_depth(r: &serde_json::Value, side: &str) -> Result<Option<(Price, u64)>> {
    let levels = depth_levels(r, side)?.into_iter();
    let best = if side == "buy" {
        levels.max_by_key(|level| level.price)
    } else {
        levels.min_by_key(|level| level.price)
    };
    Ok(best.map(|level| (level.price, level.units)))
}

fn depth_levels(r: &serde_json::Value, side: &str) -> Result<Vec<BidLevel>> {
    let mut levels = Vec::new();
    for level in r["depth"][side].as_array().ok_or("quote_depth")? {
        if !level["price"].is_number() {
            return Err("depth_price".into());
        }
        let amount = Amount::parse(&level["price"].to_string())?;
        let units = level["quantity"].as_u64().ok_or("depth_units")?;
        if amount < Amount::ZERO {
            return Err("negative_price".into());
        }
        if amount > Amount::ZERO && units > 0 {
            levels.push(BidLevel {
                price: Price::try_from(amount)?,
                units,
            });
        }
    }
    Ok(levels)
}
