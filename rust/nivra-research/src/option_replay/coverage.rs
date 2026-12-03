//! Pre-ranking option eligibility and executable exit coverage across expiries.
//!
//! Evaluates what contracts were eligible under the buy-only Nifty weekly
//! mandate and whether executable exits existed before any strategy or model
//! ranked them, surfacing gate-only capture gaps that require forward shadow
//! collection.
use super::{
    Cohort, HOLD_MS, MAX_POLL_GAP_MS, Policy, Result, SizedEntry, TAPE_UNAVAILABLE,
    complete_exit_polls, in_session_window, quote_fresh_at, size_option_entry, spot_fresh,
};
use chrono::NaiveDate;
use nivra_core::{
    execution::Quote,
    finance::{FinancialError, Price},
    market::{NiftyOptionMandate, OptionContract, OptionOrder, PaperMandate, Segment},
    time::ExchangeDate,
};
use nivra_store::market_archive::{
    ArchiveClient,
    options::{
        GateCandidate, GateObservation, OptionCoverage, OptionPoll, OptionSpot, option_coverage_at,
        option_gate_cohort, option_master, option_watermark, option_window,
    },
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const ABI: &str = "option_eligibility_coverage_v1";

/// Derivative mandate identity enforced before any strategy or model ranks
/// option candidates.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MandateSpec {
    pub underlying_key: String,
    pub underlying_symbol: String,
    pub require_weekly: bool,
}

impl MandateSpec {
    /// Default buy-only Nifty weekly index options mandate.
    pub fn nifty_weekly() -> Self {
        Self {
            underlying_key: "NSE_INDEX|Nifty 50".into(),
            underlying_symbol: "NIFTY".into(),
            require_weekly: true,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.underlying_key.is_empty()
            || self.underlying_symbol.is_empty()
            || Segment::from_key(&self.underlying_key) != Some(Segment::NseIndex)
        {
            return Err("option_mandate_invalid".into());
        }
        Ok(())
    }

    fn as_nifty_mandate(&self) -> NiftyOptionMandate<'_> {
        NiftyOptionMandate {
            underlying_key: &self.underlying_key,
            underlying_symbol: &self.underlying_symbol,
        }
    }
}

/// Pre-ranking eligibility and exit-coverage breakdown for one option expiry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ExpiryCoverage {
    pub expiry: ExchangeDate,
    pub sessions: usize,
    pub observations: usize,
    pub master_contract_observations: usize,
    pub gate_candidate_observations: usize,
    pub eligible_observations: usize,
    pub exit_covered_observations: usize,
    pub unresolved_exit_observations: usize,
    pub ineligible_reasons: BTreeMap<String, usize>,
    pub exit_gap_reasons: BTreeMap<String, usize>,
}

impl ExpiryCoverage {
    fn new(expiry: ExchangeDate) -> Self {
        Self {
            expiry,
            sessions: 0,
            observations: 0,
            master_contract_observations: 0,
            gate_candidate_observations: 0,
            eligible_observations: 0,
            exit_covered_observations: 0,
            unresolved_exit_observations: 0,
            ineligible_reasons: BTreeMap::new(),
            exit_gap_reasons: BTreeMap::new(),
        }
    }
}

/// Session-level summary of option capture completeness and eligibility.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SessionCoverage {
    pub session: NaiveDate,
    pub status: &'static str,
    pub reason: Option<String>,
    pub watermark: Option<i64>,
    pub archive_coverage: Option<OptionCoverage>,
    pub cohort_observations: usize,
    pub cohort_dropped: usize,
    pub observations_missing_master: usize,
    pub observations_missing_spot: usize,
    pub observations_stale_spot: usize,
    pub observations_outside_session: usize,
    pub master_contract_observations: usize,
    pub gate_candidate_observations: usize,
    pub master_without_gate_candidate: usize,
    pub candidates_missing_from_master: usize,
    pub eligible_observations: usize,
    pub exit_covered_observations: usize,
    pub unresolved_exit_observations: usize,
    pub gate_only_capture: bool,
}

/// Aggregate eligibility and exit-coverage totals across all inspected sessions.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct CoverageTotals {
    pub sessions: usize,
    pub sessions_with_exit_coverage: usize,
    pub observations: usize,
    pub master_contract_observations: usize,
    pub gate_candidate_observations: usize,
    pub master_without_gate_candidate: usize,
    pub candidates_missing_from_master: usize,
    pub eligible_observations: usize,
    pub exit_covered_observations: usize,
    pub unresolved_exit_observations: usize,
    pub gate_only_capture: bool,
    pub shadow_collection_required: bool,
}

/// Offline pre-ranking eligibility and exit-coverage report across sessions and expiries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct EligibilityCoverageReport {
    pub abi: &'static str,
    pub mandate: MandateSpec,
    pub sessions: Vec<SessionCoverage>,
    pub expiries: BTreeMap<ExchangeDate, ExpiryCoverage>,
    pub totals: CoverageTotals,
    pub execution_authorized: bool,
}

pub(super) enum ExitSource<'a> {
    Cohort(&'a BTreeMap<String, Option<Vec<Quote>>>),
    Window {
        window: Option<&'a [(i64, OptionPoll)]>,
        at: i64,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ExitCheck {
    Covered,
    Gap(&'static str),
}

struct EligibilityPolicy<'a> {
    replay: &'a Policy,
    mandate: &'a MandateSpec,
}

struct SessionAccumulator {
    session: NaiveDate,
    session_date: ExchangeDate,
    watermark: Option<i64>,
    archive_coverage: Option<OptionCoverage>,
    cohort_observations: usize,
    cohort_dropped: usize,
    observations_missing_master: usize,
    observations_missing_spot: usize,
    observations_stale_spot: usize,
    observations_outside_session: usize,
    master_contract_observations: usize,
    gate_candidate_observations: usize,
    master_without_gate_candidate: usize,
    candidates_missing_from_master: usize,
    eligible_observations: usize,
    exit_covered_observations: usize,
    unresolved_exit_observations: usize,
    expiries_seen: BTreeSet<ExchangeDate>,
}

impl SessionAccumulator {
    fn new(
        session: NaiveDate,
        watermark: Option<i64>,
        archive_coverage: Option<OptionCoverage>,
        cohort_observations: usize,
        cohort_dropped: usize,
    ) -> Result<Self> {
        Ok(Self {
            session,
            session_date: ExchangeDate::parse(&session.to_string())?,
            watermark,
            archive_coverage,
            cohort_observations,
            cohort_dropped,
            observations_missing_master: 0,
            observations_missing_spot: 0,
            observations_stale_spot: 0,
            observations_outside_session: 0,
            master_contract_observations: 0,
            gate_candidate_observations: 0,
            master_without_gate_candidate: 0,
            candidates_missing_from_master: 0,
            eligible_observations: 0,
            exit_covered_observations: 0,
            unresolved_exit_observations: 0,
            expiries_seen: BTreeSet::new(),
        })
    }

    fn finish(self) -> SessionCoverage {
        let gate_only_capture = self.master_without_gate_candidate > 0
            || self
                .archive_coverage
                .as_ref()
                .is_some_and(|c| c.polls > 0 && c.gates == 0)
            || (self.master_contract_observations == 0 && self.candidates_missing_from_master > 0);
        let (status, reason) = if self.cohort_observations == 0 {
            let reason = if self
                .archive_coverage
                .as_ref()
                .is_some_and(|c| c.polls > 0 && c.gates == 0)
            {
                "option_gate_cohort_empty"
            } else {
                TAPE_UNAVAILABLE
            };
            ("unavailable", Some(reason.to_owned()))
        } else if self.exit_covered_observations == 0 {
            (
                "insufficient",
                Some("option_exit_coverage_missing".to_owned()),
            )
        } else if self.unresolved_exit_observations > 0
            || self.cohort_dropped > 0
            || self.observations_missing_master > 0
            || self.observations_missing_spot > 0
            || self.observations_stale_spot > 0
            || self.candidates_missing_from_master > 0
            || self.archive_coverage.as_ref().is_some_and(|c| c.gaps > 0)
            || gate_only_capture
        {
            ("partial", None)
        } else {
            ("ready", None)
        };
        SessionCoverage {
            session: self.session,
            status,
            reason,
            watermark: self.watermark,
            archive_coverage: self.archive_coverage,
            cohort_observations: self.cohort_observations,
            cohort_dropped: self.cohort_dropped,
            observations_missing_master: self.observations_missing_master,
            observations_missing_spot: self.observations_missing_spot,
            observations_stale_spot: self.observations_stale_spot,
            observations_outside_session: self.observations_outside_session,
            master_contract_observations: self.master_contract_observations,
            gate_candidate_observations: self.gate_candidate_observations,
            master_without_gate_candidate: self.master_without_gate_candidate,
            candidates_missing_from_master: self.candidates_missing_from_master,
            eligible_observations: self.eligible_observations,
            exit_covered_observations: self.exit_covered_observations,
            unresolved_exit_observations: self.unresolved_exit_observations,
            gate_only_capture,
        }
    }
}

/// Evaluate pre-ranking contract eligibility and exit coverage over already
/// materialized option cohorts without touching the archive database.
pub fn assess_cohorts(
    policy: &Policy,
    mandate: &MandateSpec,
    cohorts: &[Cohort],
) -> Result<EligibilityCoverageReport> {
    policy.validate()?;
    mandate.validate()?;
    let eligibility = EligibilityPolicy {
        replay: policy,
        mandate,
    };
    let mut expiries = BTreeMap::new();
    let mut sessions = Vec::with_capacity(cohorts.len());
    for cohort in cohorts {
        let mut acc = SessionAccumulator::new(
            cohort.session,
            None,
            None,
            cohort.observations.len(),
            cohort.dropped,
        )?;
        for opportunity in &cohort.observations {
            assess_opportunity(
                &mut acc,
                &mut expiries,
                &eligibility,
                opportunity.at,
                &opportunity.gate,
                &opportunity.contracts,
                ExitSource::Cohort(&opportunity.exits),
            )?;
        }
        finalize_session_expiries(&acc, &mut expiries);
        sessions.push(acc.finish());
    }
    Ok(build_report(mandate.clone(), sessions, expiries))
}

/// Read option evidence across `sessions` through the existing archive entry
/// points and summarize pre-ranking eligibility and exit coverage per expiry.
pub fn read_and_assess(
    db: &mut ArchiveClient,
    policy: &Policy,
    mandate: &MandateSpec,
    sessions: &[NaiveDate],
    stop: &dyn Fn() -> bool,
) -> Result<EligibilityCoverageReport> {
    policy.validate()?;
    mandate.validate()?;
    let eligibility = EligibilityPolicy {
        replay: policy,
        mandate,
    };
    let mut expiries = BTreeMap::new();
    let mut reports = Vec::with_capacity(sessions.len());
    for &session in sessions {
        if stop() {
            return Err("decision_preempted".into());
        }
        let watermark = option_watermark(db, session)?;
        let archive_counts = option_coverage_at(db, session, watermark)?;
        let cohort = option_gate_cohort(db, session, watermark, HOLD_MS + MAX_POLL_GAP_MS + 1)?;
        let mut acc = SessionAccumulator::new(
            session,
            Some(watermark),
            Some(archive_counts),
            cohort.observations.len(),
            cohort.dropped,
        )?;
        for (at, gate) in cohort.observations {
            if stop() {
                return Err("decision_preempted".into());
            }
            let next = at.saturating_add(HOLD_MS + MAX_POLL_GAP_MS + 1);
            let contracts: BTreeMap<String, OptionContract> =
                option_master(db, session, at, watermark)?
                    .into_iter()
                    .flat_map(|master| master.contracts)
                    .map(|contract| (contract.key.clone(), contract))
                    .collect();
            let window = option_window(db, session, at, next - 1, watermark)?;
            assess_opportunity(
                &mut acc,
                &mut expiries,
                &eligibility,
                at,
                &gate,
                &contracts,
                ExitSource::Window {
                    window: window.as_deref(),
                    at,
                },
            )?;
        }
        finalize_session_expiries(&acc, &mut expiries);
        reports.push(acc.finish());
    }
    Ok(build_report(mandate.clone(), reports, expiries))
}

fn assess_opportunity(
    acc: &mut SessionAccumulator,
    expiries: &mut BTreeMap<ExchangeDate, ExpiryCoverage>,
    policy: &EligibilityPolicy<'_>,
    at: i64,
    gate: &GateObservation,
    contracts: &BTreeMap<String, OptionContract>,
    exits: ExitSource<'_>,
) -> Result<()> {
    if contracts.is_empty() {
        acc.observations_missing_master += 1;
    }
    let observation_blocker = match gate.spot.as_ref() {
        None => {
            acc.observations_missing_spot += 1;
            Some("spot_missing")
        }
        Some(spot) if !spot_fresh(spot, at) => {
            acc.observations_stale_spot += 1;
            Some("spot_stale")
        }
        Some(_) if !in_session_window(policy.replay, at) => {
            acc.observations_outside_session += 1;
            Some("outside_session")
        }
        Some(_) => None,
    };

    let mut keys: BTreeSet<&str> = contracts.keys().map(String::as_str).collect();
    for candidate in &gate.candidates {
        keys.insert(&candidate.instrument_key);
    }
    let mut obs_expiries = BTreeSet::new();
    for key in keys {
        let Some(contract) = contracts.get(key) else {
            acc.candidates_missing_from_master += 1;
            continue;
        };
        let candidate = gate.candidates.iter().find(|row| row.instrument_key == key);
        let expiry = expiries
            .entry(contract.expiry)
            .or_insert_with(|| ExpiryCoverage::new(contract.expiry));
        if obs_expiries.insert(contract.expiry) {
            expiry.observations += 1;
        }
        acc.expiries_seen.insert(contract.expiry);
        acc.master_contract_observations += 1;
        expiry.master_contract_observations += 1;
        if candidate.is_some() {
            acc.gate_candidate_observations += 1;
            expiry.gate_candidate_observations += 1;
        } else {
            acc.master_without_gate_candidate += 1;
        }

        let SizedEntry { stop, units, .. } = match check_contract_eligibility(
            acc.session_date,
            policy,
            at,
            gate.spot.as_ref(),
            observation_blocker,
            contract,
            candidate,
        )? {
            Ok(sized) => sized,
            Err(reason) => {
                *expiry.ineligible_reasons.entry(reason.into()).or_insert(0) += 1;
                continue;
            }
        };

        acc.eligible_observations += 1;
        expiry.eligible_observations += 1;
        match evaluate_exit_coverage(&exits, at, key, stop, units) {
            ExitCheck::Covered => {
                acc.exit_covered_observations += 1;
                expiry.exit_covered_observations += 1;
            }
            ExitCheck::Gap(reason) => {
                acc.unresolved_exit_observations += 1;
                expiry.unresolved_exit_observations += 1;
                *expiry.exit_gap_reasons.entry(reason.into()).or_insert(0) += 1;
            }
        }
    }
    Ok(())
}

fn mandate_error_code(err: FinancialError) -> &'static str {
    match err {
        FinancialError::InvalidOptionMandate => "invalid_option_mandate",
        FinancialError::OptionUnderlyingMismatch => "option_underlying_mismatch",
        FinancialError::OptionQuantityGrid => "option_quantity_grid",
        FinancialError::OptionShortOpen => "option_short_open",
        FinancialError::OptionExpiry => "option_expiry_hold",
        FinancialError::OptionFreezeQuantity => "option_freeze_quantity",
        _ => "invalid_option_mandate",
    }
}

fn check_contract_eligibility(
    session_date: ExchangeDate,
    policy: &EligibilityPolicy<'_>,
    at: i64,
    spot: Option<&OptionSpot>,
    observation_blocker: Option<&'static str>,
    contract: &OptionContract,
    candidate: Option<&GateCandidate>,
) -> Result<std::result::Result<SizedEntry, &'static str>> {
    if let Some(reason) = observation_blocker {
        return Ok(Err(reason));
    }
    if contract.validate().is_err() {
        return Ok(Err("option_contract_invalid"));
    }
    if policy.mandate.require_weekly && !contract.weekly {
        return Ok(Err("option_contract_not_weekly"));
    }
    let spot = spot.expect("observation_blocker catches missing spot");
    if spot.key != policy.mandate.underlying_key {
        return Ok(Err("option_underlying_mismatch"));
    }
    let Some(candidate) = candidate else {
        return Ok(Err("not_in_gate_candidates"));
    };
    if !candidate.tradable {
        return Ok(Err("candidate_untradable"));
    }
    let entry = &candidate.quote;
    if !quote_fresh_at(entry, at) {
        return Ok(Err("stale_quote"));
    }
    if entry.ask < entry.bid {
        return Ok(Err("crossed_quote"));
    }
    if let Err(err) = PaperMandate::NiftyOptionLong.admit_option(
        &OptionOrder {
            contract,
            buy: true,
            units: contract.lot_size,
            held_units: 0,
            today: session_date,
        },
        &policy.mandate.as_nifty_mandate(),
    ) {
        return Ok(Err(mandate_error_code(err)));
    }
    let sized = match size_option_entry(policy.replay.capital, policy.replay, contract, entry)? {
        Ok(sized) => sized,
        Err(reason) => return Ok(Err(reason)),
    };
    if let Err(err) = PaperMandate::NiftyOptionLong.admit_option(
        &OptionOrder {
            contract,
            buy: true,
            units: sized.units,
            held_units: 0,
            today: session_date,
        },
        &policy.mandate.as_nifty_mandate(),
    ) {
        return Ok(Err(mandate_error_code(err)));
    }
    Ok(Ok(sized))
}

pub(super) fn evaluate_exit_coverage(
    exits: &ExitSource<'_>,
    at: i64,
    key: &str,
    stop: Price,
    units: u64,
) -> ExitCheck {
    match exits {
        ExitSource::Cohort(map) => match map.get(key).and_then(Option::as_deref) {
            Some(quotes) => evaluate_exit_quotes(quotes, at, stop, units),
            None => ExitCheck::Gap("exit_tape_missing"),
        },
        ExitSource::Window { window, at: win_at } => {
            let Some(raw_polls) = window else {
                return ExitCheck::Gap("exit_archive_gap_or_overflow");
            };
            let Some(polls) = complete_exit_polls(raw_polls, *win_at, HOLD_MS, MAX_POLL_GAP_MS)
            else {
                return ExitCheck::Gap("exit_window_incomplete");
            };
            let mut quotes = Vec::with_capacity(polls.len());
            for (time, poll) in polls {
                let Some(row) = poll.rows.iter().find(|row| row.instrument_key == key) else {
                    return ExitCheck::Gap("exit_quote_missing");
                };
                let Some(quote) = row.quote.as_ref() else {
                    return ExitCheck::Gap("exit_quote_missing");
                };
                if quote.receipt != *time {
                    return ExitCheck::Gap("exit_quote_receipt_mismatch");
                }
                quotes.push(quote.clone());
            }
            evaluate_exit_quotes(&quotes, at, stop, units)
        }
    }
}

fn evaluate_exit_quotes(quotes: &[Quote], at: i64, stop: Price, units: u64) -> ExitCheck {
    if quotes.is_empty() {
        return ExitCheck::Gap("exit_window_incomplete");
    }
    if quotes
        .iter()
        .any(|quote| !quote_fresh_at(quote, quote.receipt))
    {
        return ExitCheck::Gap("stale_exit_quote");
    }
    if quotes.iter().any(|quote| quote.ask < quote.bid) {
        return ExitCheck::Gap("crossed_exit_quote");
    }
    let Some(exit) = quotes
        .iter()
        .find(|quote| quote.bid <= stop || quote.receipt >= at + HOLD_MS)
    else {
        return ExitCheck::Gap("exit_window_incomplete");
    };
    if exit.bid_units == 0 {
        return ExitCheck::Gap("exit_depth_zero");
    }
    if exit.bid_units < units {
        return ExitCheck::Gap("exit_depth_partial");
    }
    ExitCheck::Covered
}

fn finalize_session_expiries(
    acc: &SessionAccumulator,
    expiries: &mut BTreeMap<ExchangeDate, ExpiryCoverage>,
) {
    for expiry in &acc.expiries_seen {
        if let Some(row) = expiries.get_mut(expiry) {
            row.sessions += 1;
        }
    }
}

fn build_report(
    mandate: MandateSpec,
    sessions: Vec<SessionCoverage>,
    expiries: BTreeMap<ExchangeDate, ExpiryCoverage>,
) -> EligibilityCoverageReport {
    let mut totals = CoverageTotals {
        sessions: sessions.len(),
        ..CoverageTotals::default()
    };
    for s in &sessions {
        if s.exit_covered_observations > 0 {
            totals.sessions_with_exit_coverage += 1;
        }
        totals.observations += s.cohort_observations;
        totals.master_contract_observations += s.master_contract_observations;
        totals.gate_candidate_observations += s.gate_candidate_observations;
        totals.master_without_gate_candidate += s.master_without_gate_candidate;
        totals.candidates_missing_from_master += s.candidates_missing_from_master;
        totals.eligible_observations += s.eligible_observations;
        totals.exit_covered_observations += s.exit_covered_observations;
        totals.unresolved_exit_observations += s.unresolved_exit_observations;
        totals.gate_only_capture |= s.gate_only_capture;
    }
    totals.shadow_collection_required =
        sessions.is_empty() || sessions.iter().any(|session| session.status != "ready");
    EligibilityCoverageReport {
        abi: ABI,
        mandate,
        sessions,
        expiries,
        totals,
        execution_authorized: false,
    }
}
