//! Bounded buy-only Nifty weekly option runtime support.
//!
//! Phase 2 keeps the option universe, shortlist and expiry handling separate
//! from the cash scanner: the cash feature store is never reused blindly for
//! premiums and cash liquidity/circuit screens never apply to option prices.
use super::*;
use nivra_core::execution::{Portfolio, Scanner};
use nivra_core::market::{OptionCatalog, Segment};

pub(crate) mod chain;
pub(crate) mod expiry;
pub(crate) mod signal;
pub(crate) mod strategy_view;
pub(crate) mod universe;
pub(crate) use universe::{OptionUniverse, SpotQuote, prepare};

/// NSE_FO keys are the only derivative identities this runtime may read.
pub(crate) fn is_option_key(key: &str) -> bool {
    Segment::from_key(key) == Some(Segment::NseFo)
}

/// Fresh spot from the non-tradeable index feed point for the configured
/// underlying key. The index never enters the cash scanner samples, so the
/// spot is read from the index context, not the cash quote map. Missing or
/// stale spot fails closed upstream with an explicit reason; it is never
/// inferred from a contract's symbol.
pub(crate) fn spot_quote(
    index: &super::wide::IndexContext,
    c: &Config,
    now: i64,
) -> Option<SpotQuote> {
    if !c.nifty_options.enabled {
        return None;
    }
    let (price, source_at, received_at) = index.point(&c.nifty_options.underlying_key)?;
    // The original receipt is the financial freshness clock; the exchange
    // source stamp must not be later than that receipt.
    if received_at <= 0
        || source_at > received_at
        || !now
            .checked_sub(received_at)
            .is_some_and(|age| (0..=nivra_core::market::MAX_FINANCIAL_AGE_MS).contains(&age))
    {
        return None;
    }
    Some(SpotQuote {
        key: c.nifty_options.underlying_key.clone(),
        price,
        source_at,
        received_at,
    })
}

/// Bounded option shortlist plus spot for the scanner/orchestrator. Roughly
/// 80 rows, never a full chain, and no cash liquidity/circuit screens.
pub(crate) fn projection(scan: &Scanner, catalog: &OptionCatalog, now: i64) -> serde_json::Value {
    let mut rows = Vec::with_capacity(catalog.contracts.len());
    for contract in catalog.contracts.values() {
        let sample = scan.samples.get(&contract.key);
        let screening = sample.and_then(|sample| sample.current);
        let screening_receipt = sample
            .map(|sample| sample.seen)
            .filter(|receipt| *receipt > 0);
        let executable = sample.and_then(|sample| sample.executable.as_ref());
        rows.push(serde_json::json!({
            "instrument_key":contract.key,
            "symbol":contract.symbol,
            "option":match contract.option {
                nivra_core::market::InstrumentKind::Call => "call",
                nivra_core::market::InstrumentKind::Put => "put",
                _ => "unknown",
            },
            "strike":contract.strike,
            "expiry":contract.expiry,
            "lot_size":contract.lot_size,
            "tick":contract.tick,
            "freeze_quantity":contract.freeze_quantity,
            "screening_price":screening,
            "screening_age_ms":screening_receipt.and_then(|receipt| now.checked_sub(receipt)),
            "bid":executable.map(|quote| quote.bid),
            "ask":executable.map(|quote| quote.ask),
            "bid_units":executable.map(|quote| quote.bid_units),
            "ask_units":executable.map(|quote| quote.ask_units),
            "quote_receipt_ms":executable.map(|quote| quote.receipt),
            "quote_age_ms":executable.and_then(|quote| now.checked_sub(quote.receipt)),
            "financial_quote":executable.is_some(),
        }));
    }
    serde_json::json!({
        "enabled":true,
        "status":"ready",
        "underlying_key":catalog.underlying_key,
        "underlying_symbol":catalog.underlying_symbol,
        "spot":catalog.spot,
        "session":catalog.session,
        "expiry":catalog.expiry,
        "contract_count":rows.len(),
        "cash_screens_applied":false,
        "margin_ledger":false,
        "rows":rows,
    })
}

fn load_scan(c: &Config) -> Result<Scanner> {
    if !c.directory.join("paper.sqlite").exists() {
        return Ok(Scanner::default());
    }
    let db = Connection::open_with_flags(
        c.directory.join("paper.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    use rusqlite::OptionalExtension;
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='scanner')",
        [],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok(Scanner::default());
    }
    let Some(bytes) = db
        .query_row("SELECT body FROM scanner WHERE id=1", [], |r| {
            r.get::<_, String>(0)
        })
        .optional()?
    else {
        return Ok(Scanner::default());
    };
    if bytes.len() > 16_000_000 {
        return Err("option_scanner_snapshot_invalid".into());
    }
    Ok(serde_json::from_str(&bytes)?)
}

/// Additive digest evidence for the orchestrator: the bounded option
/// shortlist and spot, or an explicit unavailable reason. Never the cash
/// feature store.
pub(crate) fn snapshot(c: &Config, p: &Portfolio, now: i64) -> Result<Option<serde_json::Value>> {
    if !c.nifty_options.enabled {
        return Ok(None);
    }
    let Some(catalog) = p.options.as_ref() else {
        return Ok(Some(serde_json::json!({
            "enabled":true,
            "status":"unavailable",
            "reason":"option_catalog_unavailable",
            "cash_screens_applied":false,
        })));
    };
    let scan = load_scan(c)?;
    Ok(Some(projection(&scan, catalog, now)))
}
