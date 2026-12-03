//! Full-session as-of option replay comparing a pinned deterministic Nifty
//! weekly long rule against the frozen gate/incumbent and staying in cash.
//!
//! All execution, fee, lot, protection, partial-exit, expiry-flattening, and
//! settlement transitions go through `nivra-core`'s `Portfolio` and `decision`
//! functions. Unresolved exits remain explicit and withhold net P&L.

mod arm;

use self::arm::{ArmState, bump, evaluate_frozen_gate, evaluate_pinned_rule};
use super::{Policy, Result, TAPE_UNAVAILABLE, coverage::MandateSpec, spot_fresh};
use chrono::NaiveDate;
use nivra_core::{
    autoresearch::{ist_day, ist_minute},
    finance::{Amount, Price},
    market::{OptionCatalog, OptionContract},
    time::ExchangeDate,
};
use nivra_store::market_archive::{
    ArchiveClient, ist_midnight,
    options::{
        ContractMaster, OptionEvidence, OptionSessionTape, OptionSpot, OptionTapeBounds,
        OptionTapeEvent, OptionTapeReader, OptionTapeSummary, option_watermark,
    },
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub const ABI: &str = "option_session_replay_v1";
pub const PINNED_RULE_ID: &str = "nifty_weekly_atm_call_v1";

/// Which option side the pinned deterministic rule selects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OptionKindFilter {
    Call,
    Put,
    Both,
}

impl OptionKindFilter {
    fn matches(self, kind: nivra_core::market::InstrumentKind) -> bool {
        match self {
            Self::Call => kind == nivra_core::market::InstrumentKind::Call,
            Self::Put => kind == nivra_core::market::InstrumentKind::Put,
            Self::Both => matches!(
                kind,
                nivra_core::market::InstrumentKind::Call | nivra_core::market::InstrumentKind::Put
            ),
        }
    }
}

/// Pinned deterministic Nifty weekly long entry and exit rule parameters.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinnedRuleConfig {
    pub rule_id: String,
    pub option_kind: OptionKindFilter,
    pub max_spread_ticks: u64,
    pub stop_bps: u32,
    pub target_bps: Option<u32>,
    pub hold_ms: Option<i64>,
    pub cooldown_ms: i64,
    pub entry_cutoff_before_close_minutes: u32,
    pub decision_latency_ms: i64,
}

impl Default for PinnedRuleConfig {
    fn default() -> Self {
        Self::nifty_weekly_atm_call_v1()
    }
}

impl PinnedRuleConfig {
    pub fn nifty_weekly_atm_call_v1() -> Self {
        Self {
            rule_id: PINNED_RULE_ID.into(),
            option_kind: OptionKindFilter::Call,
            max_spread_ticks: 20,
            stop_bps: 2_000,
            target_bps: Some(3_000),
            hold_ms: Some(300_000),
            cooldown_ms: 60_000,
            entry_cutoff_before_close_minutes: 30,
            decision_latency_ms: 0,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.rule_id.trim().is_empty()
            || self.max_spread_ticks == 0
            || !(1..=9_999).contains(&self.stop_bps)
            || self
                .target_bps
                .is_some_and(|bps| !(1..=50_000).contains(&bps))
            || self.hold_ms.is_some_and(|ms| ms <= 0)
            || self.cooldown_ms < 0
            || self.decision_latency_ms < 0
        {
            return Err("option_rule_config_invalid".into());
        }
        Ok(())
    }
}

/// Frozen replay policy combining capital/fees/sizing, mandate, and expiry cutoff.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionPolicy {
    pub replay: Policy,
    pub mandate: MandateSpec,
    pub expiry_cutoff_minute: u32,
}

impl SessionPolicy {
    pub fn validate(&self) -> Result<()> {
        self.replay.validate()?;
        self.mandate.validate()?;
        if self.expiry_cutoff_minute < self.replay.session_start_minute
            || self.expiry_cutoff_minute > self.replay.session_end_minute
        {
            return Err("option_replay_session_invalid".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ReplayFill {
    pub at_ms: i64,
    pub instrument_key: String,
    pub buy: bool,
    pub units: u64,
    pub price: Price,
    pub expected_price: Price,
    pub fee: Amount,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quote_source_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quote_receipt_ms: Option<i64>,
    pub partial_remaining_units: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ReplaySettlement {
    pub at_ms: i64,
    pub instrument_key: String,
    pub expiry: ExchangeDate,
    pub units: u64,
    pub underlying: Price,
    pub underlying_receipt_ms: i64,
    pub intrinsic: Amount,
    pub turnover: Amount,
    pub fee: Amount,
    pub fee_capped_at_proceeds: bool,
    pub cash: Amount,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UnresolvedExit {
    pub instrument_key: String,
    pub units: u64,
    pub entry_price: Price,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expiry: Option<ExchangeDate>,
    pub last_mark: Price,
    pub last_marked_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_trigger: Option<String>,
    pub reason: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SessionArmReport {
    pub arm: &'static str,
    pub starting_options_cash: Amount,
    pub ending_options_cash: Amount,
    pub equity_sleeve_cash: Amount,
    pub net_pnl: Option<Amount>,
    pub resolved: bool,
    pub halted: bool,
    pub health: String,
    pub buy_fills: usize,
    pub sell_fills: usize,
    pub partial_exit_fills: usize,
    pub closed_trades: usize,
    pub settlements: usize,
    pub total_fees: Amount,
    pub max_drawdown: Amount,
    pub signals_evaluated: usize,
    pub entries_opened: usize,
    pub duplicate_signals_refused: usize,
    pub silent_held_polls: usize,
    pub gaps_while_holding: usize,
    pub delayed_refusals: BTreeMap<String, usize>,
    pub entry_refusals: BTreeMap<String, usize>,
    pub fills: Vec<ReplayFill>,
    pub settlement_records: Vec<ReplaySettlement>,
    pub unresolved_exits: Vec<UnresolvedExit>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SessionTapeReport {
    pub session: NaiveDate,
    pub watermark: i64,
    pub summary: OptionTapeSummary,
    pub master_rebuilds: usize,
    pub excluded_master_contracts: usize,
    pub missing_spot_polls: usize,
    pub stale_spot_polls: usize,
    pub gaps: usize,
    pub capture_gaps: usize,
    pub gap_reasons: BTreeMap<String, usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PairedComparison {
    pub pinned_vs_cash: Option<Amount>,
    pub pinned_vs_frozen_gate: Option<Amount>,
    pub frozen_gate_vs_cash: Option<Amount>,
    pub incumbent_had_signals: bool,
    pub reason: Option<&'static str>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SessionReplayReport {
    pub abi: &'static str,
    pub rule: PinnedRuleConfig,
    pub mandate: MandateSpec,
    pub sessions: Vec<SessionTapeReport>,
    pub watermarks: BTreeMap<NaiveDate, i64>,
    pub tape_sha256: String,
    pub rule_sha256: String,
    pub pinned_rule: SessionArmReport,
    pub frozen_gate: SessionArmReport,
    pub cash: SessionArmReport,
    pub comparison: PairedComparison,
    pub execution_authorized: bool,
}

struct ActiveSession {
    session: NaiveDate,
    session_date: ExchangeDate,
    watermark: i64,
    close_ms: i64,
    last_event_ms: i64,
    summary: OptionTapeSummary,
    settlement_spot: Option<OptionSpot>,
    master_rebuilds: usize,
    excluded_master_contracts: usize,
    missing_spot_polls: usize,
    stale_spot_polls: usize,
    gaps: usize,
    capture_gaps: usize,
    gap_reasons: BTreeMap<String, usize>,
    closed: bool,
}

pub struct SessionReplayEngine {
    policy: SessionPolicy,
    rule: PinnedRuleConfig,
    pinned: ArmState,
    gate: ArmState,
    cash: ArmState,
    tape_hasher: Sha256,
    rule_sha256: String,
    active: Option<ActiveSession>,
    sessions: Vec<SessionTapeReport>,
    watermarks: BTreeMap<NaiveDate, i64>,
    seen_sessions: BTreeSet<NaiveDate>,
}

impl SessionReplayEngine {
    pub fn new(policy: SessionPolicy, rule: PinnedRuleConfig) -> Result<Self> {
        policy.validate()?;
        rule.validate()?;
        let rule_sha256 = hex_digest(&serde_json::to_vec(&(&policy, &rule))?);
        let pinned = ArmState::new("pinned_rule", &policy)?;
        let gate = ArmState::new("frozen_gate", &policy)?;
        let cash = ArmState::new("cash", &policy)?;
        Ok(Self {
            policy,
            rule,
            pinned,
            gate,
            cash,
            tape_hasher: Sha256::new(),
            rule_sha256,
            active: None,
            sessions: Vec::new(),
            watermarks: BTreeMap::new(),
            seen_sessions: BTreeSet::new(),
        })
    }

    pub fn start_session(&mut self, session: NaiveDate, summary: OptionTapeSummary) -> Result<()> {
        if self.active.is_some() {
            return Err("option_replay_session_not_closed".into());
        }
        if !self.seen_sessions.insert(session) {
            return Err("option_replay_duplicate_session".into());
        }
        let session_date = ExchangeDate::parse(&session.to_string())?;
        let close_ms =
            ist_midnight(session) + i64::from(self.policy.replay.session_end_minute) * 60_000;
        self.tape_hasher.update(session.to_string().as_bytes());
        self.tape_hasher.update(summary.watermark.to_be_bytes());
        self.watermarks.insert(session, summary.watermark);
        self.pinned.start_session();
        self.gate.start_session();
        self.active = Some(ActiveSession {
            session,
            session_date,
            watermark: summary.watermark,
            close_ms,
            last_event_ms: close_ms,
            summary,
            settlement_spot: None,
            master_rebuilds: 0,
            excluded_master_contracts: 0,
            missing_spot_polls: 0,
            stale_spot_polls: 0,
            gaps: 0,
            capture_gaps: 0,
            gap_reasons: BTreeMap::new(),
            closed: false,
        });
        Ok(())
    }

    pub fn step(&mut self, event: &OptionTapeEvent) -> Result<()> {
        let Some(active) = self.active.as_mut() else {
            return Err("option_replay_session_not_started".into());
        };
        if event.session != active.session || event.id <= 0 || event.id > active.watermark {
            return Err("option_tape_watermark_invalid".into());
        }
        // Hash every event in deterministic as-of order for a verifiable tape digest.
        self.tape_hasher.update(event.id.to_be_bytes());
        self.tape_hasher.update(event.at_ms.to_be_bytes());
        self.tape_hasher
            .update(serde_json::to_vec(&event.evidence)?);

        let at_ms = event.at_ms;
        if ist_day(at_ms) == active.session {
            active.last_event_ms = active.last_event_ms.max(at_ms);
        }
        self.pinned
            .flush_pending_before(at_ms, &self.policy, &self.rule)?;
        self.gate
            .flush_pending_before(at_ms, &self.policy, &self.rule)?;

        let in_session = ist_day(at_ms) == active.session
            && (self.policy.replay.session_start_minute..self.policy.replay.session_end_minute)
                .contains(&ist_minute(at_ms));

        match &event.evidence {
            OptionEvidence::Master(master) => {
                record_settlement_spot(
                    &mut active.settlement_spot,
                    Some(&master.spot),
                    active.session,
                    at_ms,
                    &self.policy.mandate.underlying_key,
                );
                let (catalog, excluded) =
                    build_catalog(master, active.session_date, &self.policy.mandate)?;
                active.excluded_master_contracts += excluded;
                if let Some(catalog) = catalog {
                    active.master_rebuilds += 1;
                    self.pinned.book.options = Some(catalog.clone());
                    self.gate.book.options = Some(catalog);
                }
            }
            OptionEvidence::Held(poll) => {
                record_settlement_spot(
                    &mut active.settlement_spot,
                    poll.spot.as_ref(),
                    active.session,
                    at_ms,
                    &self.policy.mandate.underlying_key,
                );
                self.pinned.apply_quote_protection(
                    active.session,
                    at_ms,
                    &self.policy,
                    &self.rule,
                    poll,
                )?;
                self.gate.apply_quote_protection(
                    active.session,
                    at_ms,
                    &self.policy,
                    &self.rule,
                    poll,
                )?;
            }
            OptionEvidence::Poll(poll) => {
                record_settlement_spot(
                    &mut active.settlement_spot,
                    poll.spot.as_ref(),
                    active.session,
                    at_ms,
                    &self.policy.mandate.underlying_key,
                );
                match poll.spot.as_ref() {
                    None => active.missing_spot_polls += 1,
                    Some(spot) if !spot_fresh(spot, at_ms) => active.stale_spot_polls += 1,
                    Some(_) => {}
                }
                self.pinned.apply_quote_protection(
                    active.session,
                    at_ms,
                    &self.policy,
                    &self.rule,
                    poll,
                )?;
                self.gate.apply_quote_protection(
                    active.session,
                    at_ms,
                    &self.policy,
                    &self.rule,
                    poll,
                )?;
                if in_session {
                    evaluate_pinned_rule(
                        &mut self.pinned,
                        active.session_date,
                        at_ms,
                        poll,
                        &self.policy,
                        &self.rule,
                    )?;
                }
            }
            OptionEvidence::Gate(gate_obs) => {
                record_settlement_spot(
                    &mut active.settlement_spot,
                    gate_obs.spot.as_ref(),
                    active.session,
                    at_ms,
                    &self.policy.mandate.underlying_key,
                );
                if in_session {
                    evaluate_frozen_gate(
                        &mut self.gate,
                        active.session_date,
                        at_ms,
                        gate_obs,
                        &self.policy,
                        &self.rule,
                    )?;
                }
            }
            OptionEvidence::Gap(gap) => {
                active.gaps += 1;
                bump(&mut active.gap_reasons, &gap.reason);
                if !self.pinned.book.positions.is_empty() {
                    self.pinned.gaps_while_holding += 1;
                }
                if !self.gate.book.positions.is_empty() {
                    self.gate.gaps_while_holding += 1;
                }
            }
            OptionEvidence::CaptureGap(gap) => {
                active.capture_gaps += 1;
                bump(&mut active.gap_reasons, &gap.reason);
                if !self.pinned.book.positions.is_empty() {
                    self.pinned.gaps_while_holding += 1;
                }
                if !self.gate.book.positions.is_empty() {
                    self.gate.gaps_while_holding += 1;
                }
            }
        }
        Ok(())
    }

    pub fn finish_session(&mut self) -> Result<()> {
        let mut active = self
            .active
            .take()
            .ok_or("option_replay_session_not_started")?;
        if !active.closed {
            let close_at = active.last_event_ms.max(active.close_ms);
            self.pinned.close_session(
                active.session_date,
                active.settlement_spot.as_ref(),
                close_at,
                &self.policy,
                &self.rule,
            )?;
            self.gate.close_session(
                active.session_date,
                active.settlement_spot.as_ref(),
                close_at,
                &self.policy,
                &self.rule,
            )?;
            active.closed = true;
        }
        self.sessions.push(SessionTapeReport {
            session: active.session,
            watermark: active.watermark,
            summary: active.summary,
            master_rebuilds: active.master_rebuilds,
            excluded_master_contracts: active.excluded_master_contracts,
            missing_spot_polls: active.missing_spot_polls,
            stale_spot_polls: active.stale_spot_polls,
            gaps: active.gaps,
            capture_gaps: active.capture_gaps,
            gap_reasons: active.gap_reasons,
        });
        Ok(())
    }

    pub fn finish(mut self) -> Result<SessionReplayReport> {
        if self.active.is_some() {
            self.finish_session()?;
        }
        let tape_sha256 = hex_digest(&self.tape_hasher.finalize());
        let pinned_rule = self.pinned.finish()?;
        let frozen_gate = self.gate.finish()?;
        let cash = self.cash.finish()?;
        let incumbent_had_signals = frozen_gate.signals_evaluated > 0;
        let has_data = self.sessions.iter().any(|s| s.summary.events > 0);
        let pinned_vs_cash = pinned_rule
            .net_pnl
            .zip(cash.net_pnl)
            .map(|(p, c)| p.checked_sub(c))
            .transpose()?;
        let pinned_vs_frozen_gate = pinned_rule
            .net_pnl
            .zip(frozen_gate.net_pnl)
            .map(|(p, g)| p.checked_sub(g))
            .transpose()?;
        let frozen_gate_vs_cash = frozen_gate
            .net_pnl
            .zip(cash.net_pnl)
            .map(|(g, c)| g.checked_sub(c))
            .transpose()?;
        let reason = if !has_data {
            Some(TAPE_UNAVAILABLE)
        } else if !pinned_rule.resolved || !frozen_gate.resolved {
            Some("unresolved_exits_present")
        } else if !incumbent_had_signals {
            Some("gate_observations_missing")
        } else {
            None
        };
        Ok(SessionReplayReport {
            abi: ABI,
            rule: self.rule,
            mandate: self.policy.mandate,
            sessions: self.sessions,
            watermarks: self.watermarks,
            tape_sha256,
            rule_sha256: self.rule_sha256,
            pinned_rule,
            frozen_gate,
            cash,
            comparison: PairedComparison {
                pinned_vs_cash,
                pinned_vs_frozen_gate,
                frozen_gate_vs_cash,
                incumbent_had_signals,
                reason,
            },
            execution_authorized: false,
        })
    }
}

/// Pure deterministic full-session replay over already materialized session tapes.
pub fn replay_tapes(
    policy: &SessionPolicy,
    rule: &PinnedRuleConfig,
    tapes: &[OptionSessionTape],
    stop: &dyn Fn() -> bool,
) -> Result<SessionReplayReport> {
    if tapes.is_empty() {
        return Err("option_replay_sessions_required".into());
    }
    let mut engine = SessionReplayEngine::new(
        SessionPolicy {
            replay: Policy {
                fees: policy.replay.fees.clone(),
                sizing: policy.replay.sizing.clone(),
                capital: policy.replay.capital,
                session_start_minute: policy.replay.session_start_minute,
                session_end_minute: policy.replay.session_end_minute,
            },
            mandate: policy.mandate.clone(),
            expiry_cutoff_minute: policy.expiry_cutoff_minute,
        },
        rule.clone(),
    )?;
    let mut prev_session: Option<NaiveDate> = None;
    for tape in tapes {
        if prev_session.is_some_and(|prev| tape.session <= prev) {
            return Err("option_replay_sessions_unordered".into());
        }
        prev_session = Some(tape.session);
        engine.start_session(tape.session, tape.summary.clone())?;
        for event in &tape.events {
            if stop() {
                return Err("decision_preempted".into());
            }
            engine.step(event)?;
        }
        engine.finish_session()?;
    }
    engine.finish()
}

/// Bounded streaming full-session replay from TimescaleDB `option_evidence`.
pub fn read_and_replay(
    mut db: ArchiveClient,
    policy: &SessionPolicy,
    rule: &PinnedRuleConfig,
    sessions: &[NaiveDate],
    pinned_watermarks: &BTreeMap<NaiveDate, i64>,
    bounds: OptionTapeBounds,
    stop: &dyn Fn() -> bool,
) -> Result<(SessionReplayReport, ArchiveClient)> {
    if sessions.is_empty() {
        return Err("option_replay_sessions_required".into());
    }
    bounds.validate()?;
    let mut sorted = sessions.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut engine = SessionReplayEngine::new(
        SessionPolicy {
            replay: Policy {
                fees: policy.replay.fees.clone(),
                sizing: policy.replay.sizing.clone(),
                capital: policy.replay.capital,
                session_start_minute: policy.replay.session_start_minute,
                session_end_minute: policy.replay.session_end_minute,
            },
            mandate: policy.mandate.clone(),
            expiry_cutoff_minute: policy.expiry_cutoff_minute,
        },
        rule.clone(),
    )?;
    for session in sorted {
        if stop() {
            return Err("decision_preempted".into());
        }
        let watermark = match pinned_watermarks.get(&session) {
            Some(&w) if w > 0 => w,
            Some(_) => return Err("option_tape_watermark_invalid".into()),
            None => option_watermark(&mut db, session)?,
        };
        let mut reader = OptionTapeReader::open(db, session, watermark, bounds)?;
        engine.start_session(session, reader.summary().clone())?;
        while let Some(event) = reader.next_event()? {
            if stop() {
                return Err("decision_preempted".into());
            }
            engine.step(&event)?;
        }
        db = reader.finish()?;
        engine.finish_session()?;
    }
    Ok((engine.finish()?, db))
}

fn build_catalog(
    master: &ContractMaster,
    session_date: ExchangeDate,
    mandate: &MandateSpec,
) -> Result<(Option<OptionCatalog>, usize)> {
    let eligible: Vec<OptionContract> = master
        .contracts
        .iter()
        .filter(|contract| {
            contract.validate().is_ok()
                && contract.underlying_key == mandate.underlying_key
                && contract.underlying_symbol == mandate.underlying_symbol
                && (!mandate.require_weekly || contract.weekly)
                && contract.expiry >= session_date
        })
        .cloned()
        .collect();
    let Some(expiry) = eligible.iter().map(|c| c.expiry).min() else {
        return Ok((None, master.contracts.len()));
    };
    let mut seen = BTreeSet::new();
    let mut kept = Vec::new();
    for contract in eligible {
        if contract.expiry == expiry
            && kept.len() < OptionCatalog::MAX_CONTRACTS
            && seen.insert(contract.key.clone())
        {
            kept.push(contract);
        }
    }
    let excluded = master.contracts.len().saturating_sub(kept.len());
    if kept.is_empty() || master.spot.key != mandate.underlying_key {
        return Ok((None, master.contracts.len()));
    }
    match OptionCatalog::try_new(
        session_date,
        &mandate.underlying_key,
        &mandate.underlying_symbol,
        expiry,
        master.spot.price,
        kept,
    ) {
        Ok(catalog) => Ok((Some(catalog), excluded)),
        Err(_) => Ok((None, master.contracts.len())),
    }
}

fn record_settlement_spot(
    slot: &mut Option<OptionSpot>,
    candidate: Option<&OptionSpot>,
    session: NaiveDate,
    at_ms: i64,
    underlying_key: &str,
) {
    let Some(spot) = candidate else {
        return;
    };
    if spot.key != underlying_key
        || spot.source_ms <= 0
        || spot.source_ms > spot.receipt_ms
        || spot.receipt_ms <= 0
        || spot.receipt_ms > at_ms
        || ist_day(spot.receipt_ms) != session
    {
        return;
    }
    if slot
        .as_ref()
        .is_none_or(|prev| spot.receipt_ms >= prev.receipt_ms)
    {
        *slot = Some(spot.clone());
    }
}

fn hex_digest(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        let _ = write!(out, "{byte:02x}");
    }
    out
}
