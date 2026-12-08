//! Deterministic after-cost acceptance of a `strategy_actions_luau_v1` replay
//! report. Pure: the same report bytes, source bytes and thresholds give the
//! same verdict. Integrity checks run first and stop at the first failure;
//! the threshold checks then report every rule the report misses.
//!
//! A report carries two segments of one recorded window: the in-sample part and
//! the held-out part ([`split`]). Money, risk, trade count and open positions
//! are graded on the held-out part only; tape coverage and strategy failures
//! are graded on the whole window. Trade counts are recomputed from the
//! report's fill ledger, never taken from a self-reported total, and a date
//! counts only when a fill happened on it.
use crate::runtime::strategy::ABI;
use chrono::NaiveDate;
use nivra_core::strategy_metadata::{
    DataVersion, MAX_DECISION_LATENCY_MS, StrategyKind, StrategyMetadata, StrategyVersions,
};
use nivra_core::{finance::Amount, market::Segment as NseSegment, replay::digest};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// How the recorded window is cut. The most recent third of the tape's
/// sessions is held out, at least one and never the whole window, so the
/// strategy can be graded on sessions it was not shown. A change to this rule
/// alters every new report's `holdout` block.
pub(crate) const HOLDOUT_RULE: &str = "most_recent_third_v1";

const DAY_MS: i64 = 86_400_000;

/// One contiguous part of the recorded window, in IST session dates and epoch
/// milliseconds bounding the strategy's calls.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Segment {
    pub sessions: Vec<NaiveDate>,
    pub from_ms: i64,
    pub to_ms: i64,
}

/// A window split into the part a strategy was built on and the part it is
/// graded on. Both parts are non-empty and disjoint, and the held-out part is
/// always the later one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Split {
    pub in_sample: Segment,
    pub holdout: Segment,
}

/// The held-out part of a replay window: the most recent third of the sessions
/// the window covers, at least one and never all of them. A window that covers
/// fewer than two sessions has no holdout, so nothing can be registered from
/// it. `sessions` is the archived coverage, not the strategy's calls, so the
/// split is the same whatever the strategy does.
pub(crate) fn split(sessions: &[NaiveDate], from_ms: i64, to_ms: i64) -> Option<Split> {
    if from_ms > to_ms {
        return None;
    }
    let mut covered: Vec<NaiveDate> = sessions
        .iter()
        .copied()
        .filter(|day| {
            let start = nivra_core::time::ist_midnight_ms(*day);
            start <= to_ms && start.saturating_add(DAY_MS) > from_ms
        })
        .collect();
    covered.sort_unstable();
    covered.dedup();
    if covered.len() < 2 {
        return None;
    }
    let held = (covered.len() / 3).max(1);
    let (in_sample, holdout) = covered.split_at(covered.len() - held);
    let boundary = nivra_core::time::ist_midnight_ms(holdout[0]);
    // The window must reach both parts: a window that starts inside the
    // held-out part has no in-sample evidence to compare against.
    if from_ms > boundary - 1 {
        return None;
    }
    Some(Split {
        in_sample: Segment {
            sessions: in_sample.to_vec(),
            from_ms,
            to_ms: boundary - 1,
        },
        holdout: Segment {
            sessions: holdout.to_vec(),
            from_ms: boundary,
            to_ms,
        },
    })
}

/// The planner config's `strategy_acceptance` block. Absent means these
/// defaults. Drawdown and failures are rates, so they scale with capital and
/// tape length.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Thresholds {
    /// Closed round trips the held-out part must make. One position opened and
    /// fully exited is one trade, however many fills it took.
    pub min_trades: u64,
    /// Held-out net P&L after costs must be strictly above this. Never below 0.
    pub min_net_pnl: Amount,
    /// Held-out worst equity drawdown, in basis points of the replay capital.
    pub max_drawdown_bps: u32,
    /// Distinct session dates the whole window calls the strategy on.
    pub min_tape_dates: usize,
    /// Failed strategy calls over the whole window, in basis points of all calls.
    pub max_failure_bps: u32,
}
impl Default for Thresholds {
    fn default() -> Self {
        Self {
            min_trades: 10,
            min_net_pnl: Amount::ZERO,
            max_drawdown_bps: 300,
            min_tape_dates: 3,
            max_failure_bps: 100,
        }
    }
}
impl Thresholds {
    pub(crate) fn validate(&self) -> crate::runtime::Result<()> {
        if self.min_trades == 0
            || self.min_net_pnl < Amount::ZERO
            || !(1..=10_000).contains(&self.max_drawdown_bps)
            || !(1..=366).contains(&self.min_tape_dates)
            || self.max_failure_bps > 10_000
        {
            return Err("strategy_acceptance_thresholds_invalid".into());
        }
        Ok(())
    }
}

/// Why a report was not accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Reason {
    ReportHashMismatch,
    ReportInvalid,
    ReportAbiUnsupported,
    ReportNotPaperOnly,
    ReportMandateMismatch,
    SourceHashMismatch,
    HoldoutNotAvailable,
    HoldoutSplitInvalid,
    HoldoutFiguresMismatch,
    TooFewTrades,
    NetPnlTooLow,
    DrawdownTooDeep,
    TooFewTapeDates,
    TooManyStrategyFailures,
    OpenPositionsAtEnd,
}

#[derive(Deserialize)]
struct Tape {
    dates: BTreeSet<String>,
    strategy_calls: u64,
}
#[derive(Deserialize)]
struct Summary {
    trades: u64,
    net_pnl: Amount,
    worst_drawdown: Amount,
    open_positions: u64,
}
#[derive(Deserialize)]
struct Params {
    params: Value,
}
/// The held-out block a replay writes beside the report it grades.
#[derive(Deserialize)]
struct Holdout {
    rule: String,
    sessions: Vec<NaiveDate>,
    from_ms: i64,
    to_ms: i64,
    round_trips: u64,
    active_dates: Vec<NaiveDate>,
}
/// The in-sample run a replay keeps beside the held-out one.
#[derive(Deserialize)]
struct InSample {
    sessions: Vec<NaiveDate>,
    from_ms: i64,
    to_ms: i64,
    report_sha256: String,
    tape: Tape,
    summary: Summary,
    strategy_failures: BTreeMap<String, u64>,
}
#[derive(Deserialize)]
struct Fill {
    at: i64,
    instrument: FillInstrument,
    units: u64,
    buy: bool,
}
#[derive(Deserialize)]
struct FillInstrument {
    key: String,
}
/// The report fields acceptance and the library read.
#[derive(Deserialize)]
struct Report {
    abi: String,
    report_version: u32,
    paper_only: bool,
    source_sha256: String,
    parameters: Params,
    capital: Amount,
    tape: Tape,
    summary: Summary,
    strategy_failures: BTreeMap<String, u64>,
    fills: Vec<Value>,
    #[serde(default)]
    holdout: Option<Holdout>,
    #[serde(default)]
    in_sample: Option<InSample>,
}

/// What the fill ledger itself says: a self-reported trade count cannot
/// inflate it. `round_trips` counts a position opened and fully exited once,
/// however many partial sells it took; `active_dates` are the IST dates a fill
/// happened on, so a date with only a strategy call does not count as traded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Derived {
    pub round_trips: u64,
    pub sell_fills: u64,
    pub active_dates: Vec<String>,
}

pub(crate) fn derived(fills: &[Value]) -> std::result::Result<Derived, &'static str> {
    let invalid = || "strategy_replay_fill_invalid";
    let mut held = BTreeMap::<String, u64>::new();
    let mut dates = BTreeSet::<NaiveDate>::new();
    let (mut round_trips, mut sell_fills) = (0u64, 0u64);
    for fill in fills {
        let fill: Fill = serde_json::from_value(fill.clone()).map_err(|_| invalid())?;
        dates.insert(nivra_core::time::ist_date_opt(fill.at).ok_or_else(invalid)?);
        let units = held.entry(fill.instrument.key).or_default();
        if fill.buy {
            *units = units.checked_add(fill.units).ok_or_else(invalid)?;
        } else {
            sell_fills += 1;
            *units = units.checked_sub(fill.units).ok_or_else(invalid)?;
            round_trips += u64::from(*units == 0);
        }
    }
    Ok(Derived {
        round_trips,
        sell_fills,
        active_dates: dates.into_iter().map(|day| day.to_string()).collect(),
    })
}

/// A refused report: every rule it misses, in the fixed order below, with the
/// figures each rule read.
#[derive(Clone, Debug)]
pub(crate) struct Refused {
    pub reasons: Vec<Reason>,
    pub figures: Value,
}

/// The typed metadata a report's own evidence names: the executable kind its
/// ABI grades it as, the cash mandate its fill ledger traded, the horizon its
/// decision latency models, and the data, engine, risk and fee versions it
/// binds by digest. Registration stores this beside the report and every
/// entry read re-derives it, so an entry never states more than its report
/// proves. Only an executable version is ever derived here: a ranker or a bar
/// strategy cannot produce an accepted action replay, so it cannot reach paper
/// selection through this library.
pub(crate) fn metadata_of(report: &Value) -> std::result::Result<StrategyMetadata, Reason> {
    let invalid = Reason::ReportInvalid;
    let digest =
        |value: &Value| nivra_cli::canonical_json::sha256(value).map_err(|_| Reason::ReportInvalid);
    fn sha(value: &Value) -> std::result::Result<&str, Reason> {
        value
            .as_str()
            .filter(|s| s.len() == 64)
            .ok_or(Reason::ReportInvalid)
    }
    if report["abi"].as_str() != Some(ABI) {
        return Err(Reason::ReportAbiUnsupported);
    }
    if report["paper_only"] != true {
        return Err(Reason::ReportNotPaperOnly);
    }
    let manifest = sha(&report["manifest_sha256"])?;
    let events = sha(&report["events_sha256"])?;
    let engine = sha(&report["engine_sha256"])?;
    let parameters = report["parameters"].as_object().ok_or(invalid)?;
    let horizon = match parameters
        .get("decision_latency_ms")
        .map(|value| value.as_i64().ok_or(invalid))
        .transpose()?
    {
        None | Some(0) => nivra_core::strategy_metadata::SignalHorizon::ObservedReceipt,
        Some(ms) if (1..=MAX_DECISION_LATENCY_MS).contains(&ms) => {
            nivra_core::strategy_metadata::SignalHorizon::DelayedReceipt {
                decision_latency_ms: ms,
            }
        }
        Some(_) => return Err(invalid),
    };
    let risk = match parameters.get("risk_policy") {
        None => None,
        Some(policy) if policy.is_object() => Some(digest(policy)?),
        Some(_) => return Err(invalid),
    };
    let costs = &report["costs"];
    if !costs.is_object() {
        return Err(invalid);
    }
    let fee = digest(costs)?;
    // The mandate is evidence, not a label: a report that filled any
    // instrument outside the long-only NSE cash mandate did not grade a
    // cash strategy, whatever its ABI says.
    for fill in report["fills"].as_array().ok_or(invalid)? {
        let key = fill["instrument"]["key"].as_str().ok_or(invalid)?;
        if NseSegment::from_key(key) != Some(NseSegment::NseEq) {
            return Err(Reason::ReportMandateMismatch);
        }
    }
    let metadata = StrategyMetadata {
        kind: StrategyKind::Executable,
        mandate: Some(nivra_core::market::PaperMandate::CashEquity),
        signal_horizon: horizon,
        versions: StrategyVersions {
            abi: ABI.into(),
            data: DataVersion {
                manifest_sha256: manifest.into(),
                events_sha256: events.into(),
            },
            engine: engine.into(),
            risk,
            fee,
        },
        modes: StrategyKind::Executable.modes(),
    };
    metadata.validate().map_err(|_| Reason::ReportInvalid)?;
    Ok(metadata)
}

/// A report that passed every check. Only [`accept_parsed`] makes one, so only an
/// accepted strategy can be registered.
pub(crate) struct Accepted<'a> {
    pub report: &'a [u8],
    pub report_sha256: String,
    pub source: &'a [u8],
    pub source_sha256: String,
    pub params: Value,
    pub summary: Value,
    pub tape_dates: Vec<String>,
    pub thresholds: Thresholds,
    pub metadata: StrategyMetadata,
}

/// Grade stored report bytes. The host grades the tree it encoded with
/// [`accept_parsed`]; tests and the bench grade bytes they read.
#[cfg(test)]
pub(crate) fn accept<'a>(
    report: &'a [u8],
    report_sha256: &str,
    source: &'a [u8],
    thresholds: &Thresholds,
) -> Result<Accepted<'a>, Refused> {
    let refused = |reason: Reason| Refused {
        reasons: vec![reason],
        figures: Value::Null,
    };
    if digest(report) != report_sha256 {
        return Err(refused(Reason::ReportHashMismatch));
    }
    let value: Value =
        serde_json::from_slice(report).map_err(|_| refused(Reason::ReportInvalid))?;
    grade(report, &value, report_sha256, source, thresholds)
}

/// [`accept`] for a caller that made `report` from `value` with the canonical
/// encoding, so the bytes are not parsed again.
pub(crate) fn accept_parsed<'a>(
    report: &'a [u8],
    value: &Value,
    report_sha256: &str,
    source: &'a [u8],
    thresholds: &Thresholds,
) -> Result<Accepted<'a>, Refused> {
    if digest(report) != report_sha256 {
        return Err(Refused {
            reasons: vec![Reason::ReportHashMismatch],
            figures: Value::Null,
        });
    }
    grade(report, value, report_sha256, source, thresholds)
}

fn grade<'a>(
    report: &'a [u8],
    value: &Value,
    report_sha256: &str,
    source: &'a [u8],
    thresholds: &Thresholds,
) -> Result<Accepted<'a>, Refused> {
    let refused = |reason: Reason| Refused {
        reasons: vec![reason],
        figures: Value::Null,
    };
    let parsed: Report = Report::deserialize(value).map_err(|_| refused(Reason::ReportInvalid))?;
    if parsed.abi != ABI || parsed.report_version != 1 {
        return Err(refused(Reason::ReportAbiUnsupported));
    }
    if !parsed.paper_only {
        return Err(refused(Reason::ReportNotPaperOnly));
    }
    if digest(source) != parsed.source_sha256 {
        return Err(refused(Reason::SourceHashMismatch));
    }
    let metadata = metadata_of(value).map_err(refused)?;
    let derived = derived(&parsed.fills).map_err(|_| refused(Reason::ReportInvalid))?;
    verify_split(&parsed, &derived).map_err(refused)?;
    let figures = figures(&parsed, &derived);
    let rejected =
        misses(&parsed, &derived, thresholds).map_err(|_| refused(Reason::ReportInvalid))?;
    if !rejected.is_empty() {
        return Err(Refused {
            reasons: rejected,
            figures,
        });
    }
    let source_sha256 = parsed.source_sha256.clone();
    let dates = tape_dates(&parsed).into_iter().collect();
    Ok(Accepted {
        report,
        report_sha256: report_sha256.to_owned(),
        source,
        source_sha256,
        params: parsed.parameters.params,
        summary: value["summary"].clone(),
        tape_dates: dates,
        thresholds: thresholds.clone(),
        metadata,
    })
}

/// Check the split a report claims against the rule recomputed from the dates
/// it names, so a report cannot choose a kinder split, and check the held-out
/// figures it records against its own fill ledger. A report with no held-out
/// part is not refused here: it is refused by the threshold checks, with its
/// other misses, so a reader sees everything that is missing.
fn verify_split(r: &Report, derived: &Derived) -> std::result::Result<Option<Split>, Reason> {
    let (Some(holdout), Some(in_sample)) = (&r.holdout, &r.in_sample) else {
        return Ok(None);
    };
    if holdout.rule != HOLDOUT_RULE {
        return Err(Reason::HoldoutSplitInvalid);
    }
    let mut sessions: Vec<NaiveDate> = in_sample.sessions.clone();
    sessions.extend(holdout.sessions.iter().copied());
    let expected =
        split(&sessions, in_sample.from_ms, holdout.to_ms).ok_or(Reason::HoldoutSplitInvalid)?;
    let claimed = Split {
        in_sample: Segment {
            sessions: in_sample.sessions.clone(),
            from_ms: in_sample.from_ms,
            to_ms: in_sample.to_ms,
        },
        holdout: Segment {
            sessions: holdout.sessions.clone(),
            from_ms: holdout.from_ms,
            to_ms: holdout.to_ms,
        },
    };
    if claimed != expected {
        return Err(Reason::HoldoutSplitInvalid);
    }
    let active: Vec<NaiveDate> = derived
        .active_dates
        .iter()
        .filter_map(|day| day.parse().ok())
        .collect();
    if holdout.round_trips != derived.round_trips || holdout.active_dates != active {
        return Err(Reason::HoldoutFiguresMismatch);
    }
    // Each segment's calls must sit inside its own dates.
    let inside = |dates: &BTreeSet<String>, sessions: &[NaiveDate]| {
        dates.iter().all(|date| {
            date.parse()
                .is_ok_and(|day: NaiveDate| sessions.contains(&day))
        })
    };
    if !inside(&r.tape.dates, &holdout.sessions)
        || !inside(&in_sample.tape.dates, &in_sample.sessions)
        || in_sample.report_sha256.len() != 64
    {
        return Err(Reason::HoldoutSplitInvalid);
    }
    Ok(Some(claimed))
}

fn tape_dates(r: &Report) -> BTreeSet<String> {
    let mut dates = r.tape.dates.clone();
    if let Some(in_sample) = &r.in_sample {
        dates.extend(in_sample.tape.dates.iter().cloned());
    }
    dates
}

fn calls(r: &Report) -> u64 {
    r.tape.strategy_calls + r.in_sample.as_ref().map_or(0, |i| i.tape.strategy_calls)
}

fn failures(r: &Report) -> u64 {
    let alone: u64 = r.strategy_failures.values().sum();
    alone
        + r.in_sample
            .as_ref()
            .map_or(0, |i| i.strategy_failures.values().sum())
}

fn drawdown_bps(r: &Report) -> Option<i64> {
    r.summary
        .worst_drawdown
        .checked_mul(Amount::from_integer(10_000))
        .and_then(|scaled| scaled.checked_floor_ratio(r.capital))
        .ok()
        .map(|bps| i64::try_from(bps).unwrap_or(i64::MAX))
}

fn failure_bps(r: &Report) -> u64 {
    let total = calls(r);
    if total == 0 {
        return 0;
    }
    u64::try_from(u128::from(failures(r)) * 10_000 / u128::from(total)).unwrap_or(u64::MAX)
}

/// The figures every refusal names, so a reader sees what the rules read
/// without reopening the report.
fn figures(r: &Report, d: &Derived) -> Value {
    json!({
        "holdout_sessions": r.holdout.as_ref().map(|h| &h.sessions),
        "trades": d.round_trips,
        "sell_fills": d.sell_fills,
        "net_pnl": r.summary.net_pnl,
        "worst_drawdown": r.summary.worst_drawdown,
        "drawdown_bps": drawdown_bps(r),
        "active_dates": d.active_dates,
        "tape_dates": tape_dates(r).into_iter().collect::<Vec<_>>(),
        "strategy_calls": calls(r),
        "failure_bps": failure_bps(r),
        "open_positions": r.summary.open_positions,
        "in_sample": r.in_sample.as_ref().map(|i| json!({
            "sessions": i.sessions,
            "from_ms": i.from_ms,
            "to_ms": i.to_ms,
            "report_sha256": i.report_sha256,
            "net_pnl": i.summary.net_pnl,
            "worst_drawdown": i.summary.worst_drawdown,
            "sell_fills": i.summary.trades,
            "open_positions": i.summary.open_positions,
            "tape_dates": i.tape.dates,
        })),
    })
}

fn misses(
    r: &Report,
    d: &Derived,
    t: &Thresholds,
) -> Result<Vec<Reason>, nivra_core::finance::FinancialError> {
    let bps = |value: u32| Amount::from_unsigned(u64::from(value));
    let scale = Amount::from_integer(10_000);
    let checks = [
        (r.holdout.is_none(), Reason::HoldoutNotAvailable),
        (d.round_trips < t.min_trades, Reason::TooFewTrades),
        (r.summary.net_pnl <= t.min_net_pnl, Reason::NetPnlTooLow),
        (
            r.summary.worst_drawdown.checked_mul(scale)?
                > r.capital.checked_mul(bps(t.max_drawdown_bps))?,
            Reason::DrawdownTooDeep,
        ),
        (
            tape_dates(r).len() < t.min_tape_dates,
            Reason::TooFewTapeDates,
        ),
        (
            u128::from(failures(r)) * 10_000 > u128::from(calls(r)) * u128::from(t.max_failure_bps),
            Reason::TooManyStrategyFailures,
        ),
        (r.summary.open_positions > 0, Reason::OpenPositionsAtEnd),
    ];
    Ok(checks
        .into_iter()
        .filter_map(|(missed, reason)| missed.then_some(reason))
        .collect())
}
