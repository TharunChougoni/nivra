use super::*;

/// Scanner prospects with their sampled move, the only input to a scanner trigger.
pub(crate) fn candidates(projection: &Value) -> Vec<(String, Option<f64>)> {
    projection["prospects"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            Some((
                p["instrument_key"].as_str()?.to_owned(),
                p["sample_change_bps"].as_f64(),
            ))
        })
        .collect()
}

pub(crate) fn project(
    scan: &Scanner,
    instruments: &[Instrument],
    settings: &Settings,
    now: i64,
) -> Value {
    // The cash scanner projection is cash-only: NSE_FO option rows ride a
    // separate bounded shortlist and must never enter cash screens, breadth or
    // ranking. Filtering here keeps callers free to pass the combined
    // tradable allowlist.
    let cash: Vec<&Instrument> = instruments
        .iter()
        .filter(|instrument| {
            nivra_core::market::Segment::from_key(&instrument.key)
                != Some(nivra_core::market::Segment::NseFo)
        })
        .collect();
    let recommended = nivra_core::execution::ScreenPolicy::recommended();
    let policy = settings.screens.as_ref().unwrap_or(&recommended);
    let policy_valid = policy.validate().is_ok();
    struct EligibleRow<'a> {
        instrument: &'a Instrument,
        sample: &'a nivra_core::execution::Sample,
        age: Option<i64>,
        change: Option<f64>,
        rank_score: f64,
        reason: &'a str,
    }
    let mut eligible_rows: Vec<EligibleRow<'_>> = Vec::with_capacity(cash.len());
    let mut unavailable = Vec::with_capacity(100);
    let mut unavailable_count = 0_usize;
    let mut reasons = std::collections::BTreeMap::<&str, usize>::new();
    let mut changes = Vec::with_capacity(cash.len());
    let mut seen_cash = std::collections::HashSet::<&str>::with_capacity(cash.len());
    let mut universe_valid = policy_valid && cash.len() <= 100_000;
    let mut fresh = 0_usize;
    let mut stale = 0_usize;
    let mut unseen = 0_usize;
    let mut oldest = None::<i64>;
    let mut metadata_preloaded_count = 0_usize;
    let mut metadata_preloaded_oldest_age_ms = None::<i64>;
    for &instrument in &cash {
        if universe_valid
            && (instrument.key.is_empty() || !seen_cash.insert(instrument.key.as_str()))
        {
            universe_valid = false;
        }
        let sample = scan.samples.get(&instrument.key);
        if let Some(s) = sample
            && s.metadata_preloaded
        {
            metadata_preloaded_count += 1;
            if let Some(age) = s.market_fields_receipt.and_then(|at| now.checked_sub(at)) {
                metadata_preloaded_oldest_age_ms = Some(
                    metadata_preloaded_oldest_age_ms.map_or(age, |oldest: i64| oldest.max(age)),
                );
            }
        }
        let max_age = sample
            .and_then(|s| s.fresh_for_ms)
            .unwrap_or(settings.max_scan_age_ms)
            .min(if sample.is_some_and(|s| s.scan_activity.is_some()) {
                settings
                    .market_feed
                    .as_ref()
                    .map(|f| f.scan_activity_timeout_ms)
                    .unwrap_or(settings.max_scan_age_ms)
            } else {
                settings.max_scan_age_ms
            });
        let age = sample
            .filter(|s| s.seen > 0)
            .and_then(|s| now.checked_sub(s.scan_activity.unwrap_or(s.seen)));
        let reason = if sample.is_none_or(|s| s.seen == 0) {
            unseen += 1;
            sample
                .map(|s| s.reason.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("unseen")
        } else if sample.is_some_and(|s| {
            matches!(
                s.reason.as_str(),
                "no_quote_returned" | "invalid_quote" | "stale"
            )
        }) {
            stale += 1;
            sample.unwrap().reason.as_str()
        } else if age.is_none_or(|age| age < 0 || age > max_age)
            || sample
                .filter(|s| s.scan_activity.is_none())
                .and_then(|s| s.source)
                .is_some_and(|at| {
                    now.checked_sub(at)
                        .is_none_or(|age| age < 0 || age > max_age)
                })
        {
            stale += 1;
            "stale"
        } else {
            fresh += 1;
            oldest = Some(oldest.unwrap_or(0).max(age.unwrap_or(0)));
            let sample = sample.unwrap();
            let change = sample
                .history
                .first()
                .zip(sample.current.as_ref().or_else(|| sample.history.last()))
                .and_then(|(first, last)| {
                    let first = first.amount().to_f64();
                    let last = last.amount().to_f64();
                    (first > 0.0 && last.is_finite()).then_some((last / first - 1.0) * 10000.0)
                });
            if let Some(change) = change {
                changes.push(change);
            }
            let reason = if let Some(fields) = sample.market_fields.as_ref() {
                sample
                    .current
                    .as_ref()
                    .or_else(|| sample.history.last())
                    .and_then(|price| policy.reason(price.amount(), fields).ok())
                    .unwrap_or("missing_market_fields")
            } else if sample.reason == "eligible_no_signal" {
                "missing_market_fields"
            } else {
                sample.reason.as_str()
            };
            let reason = if sample.reason == "missing_market_fields" {
                "missing_market_fields"
            } else {
                reason
            };
            if reason == "eligible_no_signal" {
                let current = sample
                    .current
                    .as_ref()
                    .or_else(|| sample.history.last())
                    .map(|p| p.amount().to_f64())
                    .filter(|p| p.is_finite() && *p > 0.0);
                let window_start = sample.history.len().saturating_sub(20);
                let abs_move = current.and_then(|cur| {
                    let score = sample
                        .history
                        .get(window_start)
                        .map(|p| p.amount().to_f64())
                        .filter(|&first| first > 0.0)
                        .map_or(0.0, |first| ((cur / first - 1.0) * 10_000.0).abs());
                    score.is_finite().then_some(score)
                });
                let rank_score = match abs_move {
                    Some(score)
                        if sample.market_fields.is_some()
                            && age.is_some_and(|a| {
                                let freshness = if sample.scan_activity.is_some() {
                                    sample.fresh_for_ms.unwrap_or(settings.max_scan_age_ms)
                                } else {
                                    settings.max_scan_age_ms.min(
                                        sample.fresh_for_ms.unwrap_or(settings.max_scan_age_ms),
                                    )
                                };
                                (0..=freshness).contains(&a)
                            }) =>
                    {
                        score
                    }
                    _ => f64::NEG_INFINITY,
                };
                eligible_rows.push(EligibleRow {
                    instrument,
                    sample,
                    age,
                    change,
                    rank_score,
                    reason,
                });
            }
            reason
        };
        *reasons.entry(reason).or_default() += 1;
        if matches!(
            reason,
            "unseen" | "stale" | "no_quote_returned" | "invalid_quote" | "missing_market_fields"
        ) || sample.is_some_and(|s| s.diagnostic.is_some())
        {
            unavailable_count += 1;
            if unavailable.len() < 100 {
                unavailable.push(json!({"instrument_key":instrument.key,"symbol":instrument.symbol,"reason":reason,
                    "diagnostic":sample.and_then(|s|s.diagnostic.as_deref()),"last_observed_ms":sample.filter(|s|s.seen>0).map(|s|s.seen),"age_ms":age}));
            }
        }
    }
    // Single-pass exact parity with `rank_default_scanner_with_policy`: sort
    // eligible rows by descending 20-sample |move_bps| then key ascending
    // without re-scanning all 2,800 samples or allocating extra hash maps.
    if universe_valid {
        eligible_rows.sort_unstable_by(|a, b| {
            b.rank_score
                .total_cmp(&a.rank_score)
                .then_with(|| a.instrument.key.cmp(&b.instrument.key))
        });
    } else {
        // Invalid universe/cache admission supplies no selectable evidence.
        eligible_rows.clear();
    }
    let eligible = eligible_rows.len();
    let market_sample_count = changes.len();
    let baseline = (!changes.is_empty()).then(|| median(changes));
    eligible_rows.truncate(settings.max_prospects);
    let prospects: Vec<Value> = eligible_rows
        .into_iter()
        .map(|row| {
            let instrument = row.instrument;
            let sample = row.sample;
            json!({
                "instrument_key":instrument.key,
                "symbol":instrument.symbol,
                "observed_ms":sample.seen,
                "screening_age_ms":row.age,
                "source_ms":sample.source,
                "sampled_price_ms":sample.last,
                "latest_screening_price":sample.current.as_ref().or_else(||sample.history.last()),
                "price_kind":sample.price_kind.as_deref().unwrap_or("legacy_bid"),
                "sampled_bid_ms":if sample.price_kind.as_deref().is_none_or(|k|k=="bid"){Some(sample.last)}else{None},
                "latest_sampled_bid":if sample.price_kind.as_deref().is_none_or(|k|k=="bid"){sample.current.as_ref().or_else(||sample.history.last())}else{None},
                "sample_count":sample.history.len(),
                "sample_change_bps":row.change,
                "screening_reason":row.reason,
                "diagnostic":sample.diagnostic,
                "financial_quote":false,
                "bid":sample.executable.as_ref().map(|q|q.bid),
                "ask":sample.executable.as_ref().map(|q|q.ask),
                "bid_units":sample.executable.as_ref().map(|q|q.bid_units),
                "ask_units":sample.executable.as_ref().map(|q|q.ask_units),
                "quote_source_ms":sample.executable.as_ref().map(|q|q.source),
                "quote_age_ms":sample.executable.as_ref().and_then(|q|now.checked_sub(q.receipt)),
            })
        })
        .collect();
    let symbol_mismatches = scan
        .samples
        .values()
        .filter(|s| s.diagnostic.as_deref() == Some("symbol_mismatch"))
        .count();
    json!({"as_of_ms":now,"fresh_count":fresh,"eligible_count":eligible,"stale_count":stale,"unseen_count":unseen,
        "metadata_preloaded_count":metadata_preloaded_count,"metadata_preloaded_oldest_age_ms":metadata_preloaded_oldest_age_ms,"oldest_fresh_age_ms":oldest,"screen_reasons":reasons,"unavailable":unavailable,"unavailable_count":unavailable_count,"unavailable_truncated":unavailable_count>100,"symbol_mismatch_count":symbol_mismatches,
        "market_median_bps":baseline,"market_sample_count":market_sample_count,"presented_count":prospects.len(),
        "max_scan_age_ms":settings.max_scan_age_ms,"prospects":prospects,
        "selection":"eligible fresh samples by absolute retained price change; market median uses all fresh samples before screens/truncation",
        "limitations":"Irregular price samples are screening evidence, never executable depth. Missing metadata is unknown."})
}
