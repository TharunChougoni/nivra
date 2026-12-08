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
pub(crate) fn preloaded_metadata(
    scan: &Scanner,
    instruments: &[Instrument],
    now: i64,
) -> (usize, Option<i64>) {
    let mut count = 0;
    let mut oldest_age = None;
    for instrument in instruments {
        let Some(sample) = scan.samples.get(&instrument.key) else {
            continue;
        };
        if sample.metadata_preloaded {
            count += 1;
            if let Some(age) = sample
                .market_fields_receipt
                .and_then(|at| now.checked_sub(at))
            {
                oldest_age = Some(oldest_age.map_or(age, |oldest: i64| oldest.max(age)));
            }
        }
    }
    (count, oldest_age)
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
    let cash = instruments
        .iter()
        .filter(|instrument| {
            nivra_core::market::Segment::from_key(&instrument.key)
                != Some(nivra_core::market::Segment::NseFo)
        })
        .cloned()
        .collect::<Vec<_>>();
    let instruments = &cash[..];
    let recommended = nivra_core::execution::ScreenPolicy::recommended();
    let policy = settings.screens.as_ref().unwrap_or(&recommended);
    let mut prospects = vec![];
    let mut unavailable = vec![];
    let mut reasons = std::collections::BTreeMap::<String, usize>::new();
    let mut changes = Vec::new();
    let mut fresh = 0;
    let mut stale = 0;
    let mut unseen = 0;
    let mut oldest = None::<i64>;
    for instrument in instruments {
        let sample = scan.samples.get(&instrument.key);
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
                    let first = first.amount().to_string().parse::<f64>().ok()?;
                    let last = last.amount().to_string().parse::<f64>().ok()?;
                    (first > 0.0).then_some((last / first - 1.0) * 10000.0)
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
                prospects.push(json!({"instrument_key":instrument.key,"symbol":instrument.symbol,"observed_ms":sample.seen,"screening_age_ms":age,"source_ms":sample.source,"sampled_price_ms":sample.last,"latest_screening_price":sample.current.as_ref().or_else(||sample.history.last()),"price_kind":sample.price_kind.as_deref().unwrap_or("legacy_bid"),"sampled_bid_ms":if sample.price_kind.as_deref().is_none_or(|k|k=="bid"){Some(sample.last)}else{None},"latest_sampled_bid":if sample.price_kind.as_deref().is_none_or(|k|k=="bid"){sample.current.as_ref().or_else(||sample.history.last())}else{None},"sample_count":sample.history.len(),"sample_change_bps":change,"screening_reason":reason,"diagnostic":sample.diagnostic,"financial_quote":false,
                    "bid":sample.executable.as_ref().map(|q|q.bid),"ask":sample.executable.as_ref().map(|q|q.ask),
                    "bid_units":sample.executable.as_ref().map(|q|q.bid_units),"ask_units":sample.executable.as_ref().map(|q|q.ask_units),
                    "quote_source_ms":sample.executable.as_ref().map(|q|q.source),"quote_age_ms":sample.executable.as_ref().and_then(|q|now.checked_sub(q.receipt))}));
            }
            reason
        };
        *reasons.entry(reason.to_owned()).or_default() += 1;
        if matches!(
            reason,
            "unseen" | "stale" | "no_quote_returned" | "invalid_quote" | "missing_market_fields"
        ) || sample.is_some_and(|s| s.diagnostic.is_some())
        {
            unavailable.push(json!({"instrument_key":instrument.key,"symbol":instrument.symbol,"reason":reason,
                "diagnostic":sample.and_then(|s|s.diagnostic.as_deref()),"last_observed_ms":sample.filter(|s|s.seen>0).map(|s|s.seen),"age_ms":age}));
        }
    }
    // The built-in composition owns default ranking. Keep presentation and
    // diagnostics separate so existing journals and model evidence stay identical.
    let universe: Vec<_> = instruments.iter().map(|i| i.key.clone()).collect();
    let default_ranking = nivra_core::strategy::evaluate_default_scanner_with_policy(
        &nivra_core::strategy::StrategySpec::default(),
        scan,
        &universe,
        now,
        settings.max_scan_age_ms,
        policy,
    );
    if let Ok(ranking) = default_ranking {
        let ranks: std::collections::BTreeMap<_, _> = ranking
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.score.is_some())
            .map(|(rank, row)| (row.key.as_str(), rank))
            .collect();
        prospects.sort_by_key(|row| {
            ranks
                .get(row["instrument_key"].as_str().unwrap_or_default())
                .copied()
                .unwrap_or(usize::MAX)
        });
    } else {
        // Invalid universe/cache admission supplies no selectable evidence.
        prospects.clear();
    }
    let eligible = prospects.len();
    let baseline = (!changes.is_empty()).then(|| median(changes.clone()));
    prospects.truncate(settings.max_prospects);
    let unavailable_count = unavailable.len();
    unavailable.truncate(100);
    let symbol_mismatches = scan
        .samples
        .values()
        .filter(|s| s.diagnostic.as_deref() == Some("symbol_mismatch"))
        .count();
    let (metadata_preloaded_count, metadata_preloaded_oldest_age_ms) =
        preloaded_metadata(scan, instruments, now);
    json!({"as_of_ms":now,"fresh_count":fresh,"eligible_count":eligible,"stale_count":stale,"unseen_count":unseen,
        "metadata_preloaded_count":metadata_preloaded_count,"metadata_preloaded_oldest_age_ms":metadata_preloaded_oldest_age_ms,"oldest_fresh_age_ms":oldest,"screen_reasons":reasons,"unavailable":unavailable,"unavailable_count":unavailable_count,"unavailable_truncated":unavailable_count>100,"symbol_mismatch_count":symbol_mismatches,
        "market_median_bps":baseline,"market_sample_count":changes.len(),"presented_count":prospects.len(),
        "max_scan_age_ms":settings.max_scan_age_ms,"prospects":prospects,
        "selection":"eligible fresh samples by absolute retained price change; market median uses all fresh samples before screens/truncation",
        "limitations":"Irregular price samples are screening evidence, never executable depth. Missing metadata is unknown."})
}
