//! Futures contract authority and admission gate.
use crate::{execution::Result, time::ExchangeDate};
use serde::{Deserialize, Serialize};

/// Verified effective-date authority for a futures contract table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContractTermsAuthority {
    pub master_revision: String,
    pub master_sha256: String,
    pub effective_from: ExchangeDate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_to: Option<ExchangeDate>,
}

impl ContractTermsAuthority {
    pub fn validate(&self) -> Result<()> {
        if self.master_revision.trim().is_empty()
            || !crate::hash::is_sha256_hex(&self.master_sha256)
            || self.effective_to.is_some_and(|to| to < self.effective_from)
        {
            return Err("futures_contract_authority_invalid".into());
        }
        Ok(())
    }

    pub fn covers(&self, day: ExchangeDate) -> bool {
        day >= self.effective_from && self.effective_to.is_none_or(|to| day <= to)
    }
}

/// Lifecycle stage for admitting a futures strategy, mirroring options policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FuturesStage {
    Research,
    Replay,
    Shadow,
    Paper,
}

/// Evidence presented to the futures admission gate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FuturesAdmissionEvidence {
    pub contract_authority_verified: bool,
    pub dated_margin_verified: bool,
    pub settlement_authority_verified: bool,
    pub replay_parity_passed: bool,
    pub shadow_sessions: u32,
    pub min_shadow_sessions: u32,
    pub exit_coverage_bps: u32,
    pub min_exit_coverage_bps: u32,
    pub unresolved_settlements: u32,
    pub margin_deficit_violations: u32,
    pub comparator_ahead_after_costs: bool,
    pub owner_authorized: bool,
}

/// Deterministic admission gate for futures replay, shadow and paper execution.
pub fn evaluate_admission(
    stage: FuturesStage,
    evidence: &FuturesAdmissionEvidence,
) -> std::result::Result<(), &'static str> {
    if !evidence.contract_authority_verified {
        return Err("futures_contract_authority_unavailable");
    }
    if stage == FuturesStage::Research {
        return Ok(());
    }
    if !evidence.dated_margin_verified {
        return Err("futures_margin_authority_unavailable");
    }
    if !evidence.settlement_authority_verified {
        return Err("futures_settlement_authority_unavailable");
    }
    if stage == FuturesStage::Replay {
        return Ok(());
    }
    if !evidence.replay_parity_passed {
        return Err("futures_replay_parity_required");
    }
    if evidence.unresolved_settlements > 0 {
        return Err("futures_unresolved_settlements");
    }
    if stage == FuturesStage::Shadow {
        return Ok(());
    }
    if evidence.shadow_sessions < evidence.min_shadow_sessions.max(1) {
        return Err("futures_shadow_sessions_insufficient");
    }
    if evidence.exit_coverage_bps < evidence.min_exit_coverage_bps {
        return Err("futures_exit_coverage_insufficient");
    }
    if evidence.margin_deficit_violations > 0 {
        return Err("futures_margin_deficit_history");
    }
    if !evidence.comparator_ahead_after_costs {
        return Err("futures_comparator_not_ahead");
    }
    if !evidence.owner_authorized {
        return Err("futures_owner_authorization_required");
    }
    Ok(())
}
