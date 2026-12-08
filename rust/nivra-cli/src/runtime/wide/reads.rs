//! Scanner and executable quote reads for the wide controller.
use super::*;
use nivra_core::{
    decision::sync_remaining_depth,
    execution::MarketFields,
    intraday::{Clock, Features, Receipt},
};

#[allow(clippy::too_many_arguments)] // Preserve original receipt separately from the processing clock.
pub(super) fn scan_rest_rows(
    scan: &mut Scanner,
    instruments: &[Instrument],
    rows: &serde_json::Map<String, serde_json::Value>,
    receipt: i64,
    now: i64,
    stale_ms: i64,
    metadata_only: bool,
    mut feature_store: Option<&mut FeatureStore>,
) -> Result<()> {
    // One pass over the batch: each token maps to its first row and how many
    // rows carry it, so a duplicate still refuses the batch.
    let mut by_token = std::collections::HashMap::<&str, (&serde_json::Value, usize)>::new();
    for row in rows.values() {
        if let Some(token) = row["instrument_token"].as_str() {
            by_token.entry(token).or_insert((row, 0)).1 += 1;
        }
    }
    for instrument in instruments {
        let matched = by_token.get(instrument.key.as_str());
        if matched.is_some_and(|(_, count)| *count > 1) {
            return Err("duplicate_quote".into());
        }
        let Some((row, _)) = matched else {
            if metadata_only {
                scan.samples
                    .entry(instrument.key.clone())
                    .or_default()
                    .diagnostic = Some("no_quote_returned".into());
            } else {
                scan.missing(&instrument.key, "no_quote_returned");
            }
            continue;
        };
        let fields = MarketFields::from_row(row);
        let sample = scan.samples.entry(instrument.key.clone()).or_default();
        sample.diagnostic = (row["symbol"] != instrument.symbol).then(|| "symbol_mismatch".into());
        if let Ok(fields) = &fields {
            if sample
                .market_fields_receipt
                .is_none_or(|previous| receipt >= previous)
            {
                sample.metadata_preloaded = false;
                sample.market_fields = Some(fields.clone());
                sample.market_fields_receipt = Some(receipt);
            }
            if let Ok(source) = data::quote_source(row) {
                let touch = data::parse_row(
                    row,
                    receipt,
                    &instrument.key,
                    &instrument.symbol,
                    instrument.tick,
                )
                .ok();
                sample.observe_intraday(Features::reduce(Receipt::from_fields(
                    Clock::at(source, receipt),
                    fields,
                    touch,
                )));
            }
        }
        // Incomplete REST metadata must not erase retained fields or renew their receipt.
        if metadata_only {
            continue;
        }
        let price =
            nivra_core::execution::number(&row["last_price"]).and_then(|p| Ok(Price::try_from(p)?));
        match (price, data::quote_source(row)) {
            (Ok(price), Ok(source)) => {
                if let Some(store) = feature_store.as_deref_mut() {
                    observe_feature(store, &instrument.key, price, receipt);
                }
                scan.observe_price(
                    now,
                    &instrument.key,
                    price,
                    source,
                    receipt,
                    stale_ms,
                    fields.as_ref().ok(),
                )?;
            }
            _ => scan.missing(&instrument.key, "invalid_quote"),
        }
    }
    Ok(())
}
pub(super) struct FetchedQuoteRows {
    pub(super) requested: i64,
    pub(super) receipt: i64,
    pub(super) raw: String,
    /// The validated `data` object of the provider body.
    pub(super) rows: serde_json::Map<String, serde_json::Value>,
}

/// What one committed quote read did to the book and the archive.
pub(super) struct ReadOutcome {
    /// A read or data failure for the dashboard; the receipt was still handled.
    pub(super) failure: Option<String>,
    /// The reason the archive could not take this receipt, when it could not.
    pub(super) archive: Option<String>,
    /// Whether this read actually staged a receipt. Only a staged receipt
    /// proves the archive has recovered.
    pub(super) staged: bool,
}

impl ReadOutcome {
    fn from_evidence(evidence: &QuoteEvidence) -> Self {
        Self {
            failure: None,
            archive: evidence.archive_failure().map(str::to_owned),
            staged: evidence.archive_failure().is_none(),
        }
    }

    pub(super) fn failed(code: impl Into<String>) -> Self {
        Self {
            failure: Some(code.into()),
            archive: None,
            staged: false,
        }
    }
}

#[cfg(test)]
impl FetchedQuoteRows {
    pub(in crate::runtime::wide) fn from_raw(requested: i64, receipt: i64, raw: String) -> Self {
        let mut body: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let serde_json::Value::Object(rows) = body["data"].take() else {
            panic!("invalid fixture quote data");
        };
        Self {
            requested,
            receipt,
            raw,
            rows,
        }
    }
}

/// Commit the receipt bytes to the archive before the ledger can publish a
/// reference. A failure is explicit evidence debt: the caller records a gap at
/// the original receipt time instead of a reference it cannot honour.
pub(super) fn stage_quote(
    writer: Option<&super::super::market_archive::capture::Writer>,
    purpose: &str,
    receipt: i64,
    raw: &str,
) -> QuoteEvidence {
    let Some(writer) = writer else {
        return QuoteEvidence::gap(purpose, receipt, "archive_capture_unavailable".into(), raw);
    };
    match writer.stage_batch(&[raw]) {
        Ok(1) => {
            QuoteEvidence::recorded(nivra_store::market_archive::quote_reference(purpose, raw))
        }
        Ok(_) => QuoteEvidence::gap(purpose, receipt, "archive_spool_unavailable".into(), raw),
        Err(error) => QuoteEvidence::gap(purpose, receipt, failure_code(error.as_ref()), raw),
    }
}

pub(super) enum QuoteReadTarget<'a> {
    Held {
        depth_sink: Option<&'a mut Scanner>,
    },
    Plan,
    Options {
        scan: &'a mut Scanner,
        spot: Option<super::super::options::SpotQuote>,
    },
    Shadow,
    Depth {
        scan: &'a mut Scanner,
    },
    Scan(&'a mut Scanner),
}

pub(super) enum QuoteReadError {
    Transport(String),
    Invalid { receipt: i64, reason: &'static str },
}

pub(super) fn fetch_quote_rows(
    client: &data::Client,
    c: &Config,
    instruments: &[Instrument],
) -> std::result::Result<FetchedQuoteRows, QuoteReadError> {
    let keys = instruments
        .iter()
        .map(|i| i.key.as_str())
        .collect::<Vec<_>>();
    let (requested, receipt, raw) = client
        .quotes(c, &keys)
        .map_err(|error| QuoteReadError::Transport(failure_code(error.as_ref())))?;
    let invalid = |reason| QuoteReadError::Invalid { receipt, reason };
    let mut body: serde_json::Value =
        serde_json::from_str(&raw).map_err(|_| invalid("invalid_quote_json"))?;
    if body["status"] != "success" {
        return Err(invalid("invalid_quote_status"));
    }
    let serde_json::Value::Object(rows) = body["data"].take() else {
        return Err(invalid("invalid_quote_data"));
    };
    Ok(FetchedQuoteRows {
        requested,
        receipt,
        raw,
        rows,
    })
}

pub(super) fn record_read_failure(
    error: QuoteReadError,
    db: &mut Connection,
    c: &Config,
    p: &mut Portfolio,
    supervised: bool,
    trading: bool,
) -> Result<String> {
    match error {
        // A side lane (options, depth, scanner) that cannot reach the broker
        // leaves the cash book alone: no quote it would have carried can fill.
        QuoteReadError::Transport(reason) if !trading => Ok(reason),
        QuoteReadError::Transport(reason) => {
            if supervised {
                block_read_failure(db, c, p, &reason);
            }
            p.health = "read_unavailable_no_financial_action".into();
            persist(db, c, p, millis(), None, None, "read_unavailable")?;
            Ok(reason)
        }
        QuoteReadError::Invalid { receipt, reason } => {
            if supervised {
                block_data_failure(db, c, p);
            }
            persist(db, c, p, millis(), Some(receipt), None, reason)?;
            Ok(reason.into())
        }
    }
}

pub(super) fn update_regime_references(
    scan: &mut Scanner,
    rows: &serde_json::Map<String, serde_json::Value>,
    receipt: i64,
    event_config: Option<&planner::PlannerConfig>,
) {
    if !event_config.is_some_and(|cfg| {
        cfg.runs_strategies()
            || cfg
                .discovery
                .as_ref()
                .and_then(|d| d.strategy_selection.as_ref())
                .is_some_and(|s| s.enabled)
    }) {
        return;
    }
    for row in rows.values() {
        if let Some(sample) = row["instrument_token"]
            .as_str()
            .and_then(|key| scan.samples.get_mut(key))
        {
            sample.regime_references = (|| {
                let close =
                    Price::try_from(nivra_core::execution::number(&row["ohlc"]["close"]).ok()?)
                        .ok()?;
                let open =
                    Price::try_from(nivra_core::execution::number(&row["ohlc"]["open"]).ok()?)
                        .ok()?;
                Some((receipt, close, open))
            })();
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_scanner_metadata(
    fetched: FetchedQuoteRows,
    c: &Config,
    db: &mut Connection,
    p: &mut Portfolio,
    instruments: &[Instrument],
    scan: &mut Scanner,
    event_config: Option<&planner::PlannerConfig>,
    writer: Option<&super::super::market_archive::capture::Writer>,
) -> Result<ReadOutcome> {
    let FetchedQuoteRows {
        requested,
        receipt,
        raw,
        rows,
    } = fetched;
    // Names with a streaming price only need the REST metadata; a name the
    // socket has not priced takes its price from the walk.
    let (streamed, unpriced): (Vec<_>, Vec<_>) = instruments.iter().cloned().partition(|i| {
        scan.samples
            .get(&i.key)
            .is_some_and(|sample| sample.scan_activity.is_some())
    });
    let now = millis();
    let result = scan_rest_rows(scan, &streamed, &rows, receipt, now, 2000, true, None)
        .and_then(|()| scan_rest_rows(scan, &unpriced, &rows, receipt, now, 2000, false, None));
    if result.is_err() {
        persist(
            db,
            c,
            p,
            millis(),
            Some(receipt),
            None,
            "duplicate_metadata_quote",
        )?;
        return Ok(ReadOutcome::failed("duplicate_quote"));
    }
    update_regime_references(scan, &rows, receipt, event_config);
    let archive=serde_json::json!({"source":"upstox-readonly-v1","purpose":"scanner_metadata","requested_ms":requested,"received_ms":receipt,"body":raw}).to_string();
    let evidence = stage_quote(writer, "scanner_metadata", receipt, &archive);
    persist_scanner_metadata(db, c, p, millis(), receipt, &evidence)?;
    Ok(ReadOutcome::from_evidence(&evidence))
}

pub(super) fn persist_scanner_metadata(
    db: &mut Connection,
    c: &Config,
    p: &Portfolio,
    at: i64,
    receipt: i64,
    evidence: &QuoteEvidence,
) -> Result<()> {
    persist(
        db,
        c,
        p,
        at,
        Some(receipt),
        Some(evidence.body()),
        evidence.event("scanner_metadata"),
    )?;
    Ok(())
}

/// A depth read attaches the executable quote, and the open interest the
/// same row reports, to the sample it read (#38).
pub(super) fn attach_depth(
    scan: &mut Scanner,
    quotes: &BTreeMap<String, Quote>,
    rows: &serde_json::Map<String, serde_json::Value>,
) {
    for row in rows.values() {
        let Some(key) = row["instrument_token"].as_str() else {
            continue;
        };
        let (Some(sample), Some(quote)) = (scan.samples.get_mut(key), quotes.get(key)) else {
            continue;
        };
        if let Ok(fields) = MarketFields::from_row(row) {
            if sample
                .market_fields_receipt
                .is_none_or(|previous| quote.receipt >= previous)
            {
                sample.metadata_preloaded = false;
                sample.market_fields = Some(fields.clone());
                sample.market_fields_receipt = Some(quote.receipt);
            }
            sample.observe_intraday(Features::reduce(Receipt::from_fields(
                quote.clock(),
                &fields,
                Some(quote.clone()),
            )));
        } else {
            // Options or incomplete rows can still carry valid executable depth.
            // The sample decides whether this quote is newer than the one it holds.
            sample.observe_intraday(Features::reduce(Receipt {
                clock: quote.clock(),
                vwap: None,
                volume: None,
                buy_quantity: None,
                sell_quantity: None,
                touch: Some(quote.clone()),
                levels: Default::default(),
            }));
        }
        // Open interest follows the depth read the sample now carries, matched by
        // receipt and source time so a later edit to that depth still counts.
        if sample
            .executable
            .as_ref()
            .is_some_and(|q| (q.receipt, q.source) == (quote.receipt, quote.source))
        {
            sample.open_interest = row["oi"]
                .as_f64()
                .filter(|oi| oi.is_finite() && *oi >= 0.0)
                .map(|oi| oi as u64);
        }
    }
}

#[allow(clippy::too_many_arguments)] // Explicit original receipt tracking; never resample it.
pub(super) fn apply_executable_quotes(
    fetched: FetchedQuoteRows,
    c: &Config,
    db: &mut Connection,
    p: &mut Portfolio,
    instruments: &[Instrument],
    last_fresh_receipt: &mut Option<i64>,
    event_config: Option<&planner::PlannerConfig>,
    feature_store: &Arc<Mutex<FeatureStore>>,
    mut target: QuoteReadTarget<'_>,
    shadow: Option<&strategy_run::shadow::ShadowSlot>,
    writer: Option<&super::super::market_archive::capture::Writer>,
    buy_gate: Option<&'static str>,
) -> Result<ReadOutcome> {
    let FetchedQuoteRows {
        requested,
        receipt,
        raw,
        rows,
    } = fetched;
    let mut quotes = BTreeMap::new();
    let mut duplicate = BTreeSet::new();
    let mut by_key = std::collections::HashMap::with_capacity(instruments.len());
    for i in instruments {
        by_key.entry(i.key.as_str()).or_insert(i);
    }
    for row in rows.values() {
        let Some(&i) = row["instrument_token"]
            .as_str()
            .and_then(|token| by_key.get(token))
        else {
            continue;
        };
        if !duplicate.insert(i.key.clone()) {
            if matches!(target, QuoteReadTarget::Shadow) {
                return Ok(ReadOutcome::failed("duplicate_quote"));
            }
            if matches!(target, QuoteReadTarget::Options { .. })
                && let Some(writer) = writer
            {
                writer.options.offer(
                    c.session,
                    receipt,
                    crate::runtime::market_archive::options::gap("option_duplicate_quote"),
                );
            }
            if event_config.is_some() {
                block_data_failure(db, c, p);
            }
            persist(db, c, p, millis(), Some(receipt), None, "duplicate_quote")?;
            return Ok(ReadOutcome::failed("duplicate_quote"));
        }
        if let Ok(q) = data::parse_row(row, receipt, &i.key, &i.symbol, i.tick) {
            quotes.insert(i.key.clone(), q);
        }
    }
    use crate::runtime::market_archive::options as evidence;
    use nivra_store::market_archive::options::{OptionEvidence, OptionPoll};
    let option_poll = matches!(target, QuoteReadTarget::Options { .. });
    let held_depth = matches!(
        target,
        QuoteReadTarget::Held {
            depth_sink: Some(_)
        }
    );
    if let Some(writer) = writer.filter(|_| option_poll || held_depth) {
        let observations = instruments
            .iter()
            .filter(|i| crate::runtime::options::is_option_key(&i.key))
            .map(|i| {
                let row = rows.values().find(|row| row["instrument_token"] == i.key);
                evidence::observation(&i.key, row, quotes.get(&i.key))
            })
            .collect::<Vec<_>>();
        if !observations.is_empty() {
            let spot = match &target {
                QuoteReadTarget::Options { spot, .. } => spot.as_ref().map(evidence::spot),
                _ => None,
            };
            let poll = OptionPoll {
                requested_ms: requested,
                spot,
                rows: observations,
            };
            let event = if option_poll {
                OptionEvidence::Poll(poll)
            } else {
                OptionEvidence::Held(poll)
            };
            writer.options.offer(c.session, receipt, event);
        }
    }
    if matches!(target, QuoteReadTarget::Shadow) {
        let purpose = "execution_or_protection";
        let archive = serde_json::json!({"source":"upstox-readonly-v1","purpose":purpose,
            "requested_ms":requested,"received_ms":receipt,"body":raw});
        let evidence = stage_quote(writer, purpose, receipt, &archive.to_string());
        if let Some(slot) = shadow {
            if quotes.len() != instruments.len() {
                slot.receipt_gap();
            }
            slot.receipts(quotes);
        }
        return Ok(ReadOutcome::from_evidence(&evidence));
    }
    if let Some(slot) = shadow {
        slot.receipts(
            quotes
                .iter()
                .filter(|(key, _)| {
                    nivra_core::sleeve::Sleeve::of_key(key) == nivra_core::sleeve::Sleeve::Cash
                })
                .map(|(key, quote)| (key.clone(), quote.clone()))
                .collect(),
        );
    }
    let purpose = if matches!(target, QuoteReadTarget::Scan(_)) {
        "scanner"
    } else {
        "execution_or_protection"
    };
    let held_positions = matches!(target, QuoteReadTarget::Held { .. });
    let cache = match &mut target {
        QuoteReadTarget::Held {
            depth_sink: Some(scan),
        }
        | QuoteReadTarget::Options { scan, .. }
        | QuoteReadTarget::Depth { scan, .. } => Some((scan, true)),
        QuoteReadTarget::Scan(scan) => {
            let mut store = feature_store
                .lock()
                .map_err(|_| Fail::new("feature_store_lock"))?;
            scan_rest_rows(
                scan,
                instruments,
                &rows,
                receipt,
                millis(),
                event_config
                    .and_then(|c| c.discovery.as_ref())
                    .map(|d| d.max_scan_age_ms)
                    .unwrap_or(2000),
                false,
                Some(&mut store),
            )?;
            update_regime_references(scan, &rows, receipt, event_config);
            Some((scan, false))
        }
        QuoteReadTarget::Held { depth_sink: None }
        | QuoteReadTarget::Plan
        | QuoteReadTarget::Shadow => None,
    };
    let archive=serde_json::json!({"source":"upstox-readonly-v1","purpose":purpose,"requested_ms":requested,"received_ms":receipt,"body":raw}).to_string();
    let policy = event_config
        .and_then(|cfg| cfg.discovery.as_ref())
        .and_then(|d| d.screens.clone())
        .unwrap_or_else(nivra_core::execution::ScreenPolicy::recommended);
    let allowed_buys = instruments
        .iter()
        .filter(|instrument| {
            // Cash liquidity/circuit screens never apply to option premiums.
            // An option buy is screened only by a fresh executable receipt.
            if nivra_core::market::Segment::from_key(&instrument.key)
                == Some(nivra_core::market::Segment::NseFo)
            {
                return quotes.get(&instrument.key).is_some_and(|quote| {
                    quote.fresh(millis(), nivra_core::market::MAX_FINANCIAL_AGE_MS)
                        && quote.ask >= quote.bid
                });
            }
            quotes
                .get(&instrument.key)
                .zip(
                    rows.values()
                        .find(|row| row["instrument_token"] == instrument.key),
                )
                .is_some_and(|(quote, row)| {
                    Scanner::market_allows_with_policy(millis(), instrument, quote, row, &policy)
                })
        })
        .map(|i| i.key.clone())
        .collect::<BTreeSet<_>>();
    let evidence = stage_quote(writer, purpose, receipt, &archive);
    let buys = if evidence.archive_failure().is_some() {
        // The evidence the screen would rely on is not durable. Protection and
        // sells below still run; no buy may take new risk on this receipt.
        BuyPolicy::Refuse("archive_unavailable")
    } else {
        buy_gate.map_or(BuyPolicy::Screen(Some(&allowed_buys)), BuyPolicy::Refuse)
    };
    let remaining_quotes = commit_quotes_screened(
        db,
        c,
        p,
        &quotes,
        receipt,
        &evidence,
        millis,
        buys,
        held_positions,
    )?;
    if let Some((scan, attach)) = cache {
        if attach {
            attach_depth(scan, &quotes, &rows);
        }
        for (key, remaining) in &remaining_quotes {
            if let Some(current) = scan
                .samples
                .get_mut(key)
                .and_then(|sample| sample.executable.as_mut())
            {
                sync_remaining_depth(current, remaining);
            }
        }
    }
    if !event_config.is_some_and(planner::PlannerConfig::uses_pi_paper)
        && let Ok(binding) = book_binding(c)
    {
        for review in &p.exit_reviews {
            let _ = redecision::enqueue_exit_review(
                db,
                &binding,
                &review.instrument_key,
                &review.reason,
                review.at_ms,
            );
        }
    }
    if !p.halted && event_config.is_some() && redecision::check_existing_authority(db, c).is_err() {
        planner_incident(db, c, p, millis())?;
    }
    if let Some(receipt) = quotes
        .values()
        .filter(|q| q.fresh(millis(), nivra_core::market::MAX_FINANCIAL_AGE_MS))
        .map(|q| q.receipt)
        .max()
    {
        *last_fresh_receipt = Some(receipt);
    }
    Ok(ReadOutcome::from_evidence(&evidence))
}
