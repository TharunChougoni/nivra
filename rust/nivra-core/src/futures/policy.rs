//! Futures contract authority, admission gate, controller risk policy,
//! shared-wallet collateral isolation, and research-only continuous series.
use crate::{
    execution::{Portfolio, Result},
    finance::{Amount, Money, Price},
    futures::{FuturesBook, FuturesInput},
    sleeve::{Allocation, Sleeve},
    time::{ExchangeDate, Timestamp},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

fn sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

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
            || !sha256_hex(&self.master_sha256)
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

/// Controller-level response to a margin deficit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarginDeficitPolicy {
    BlockNewRisk,
    ReduceOnly,
    ForceSquareOff,
}

/// Controller-level response to stale or missing settlement input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StaleSettlementPolicy {
    HaltNewRisk,
    HoldAndAlert,
}

/// Controller-level risk policy for a futures sleeve.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FuturesRiskPolicy {
    pub margin_deficit: MarginDeficitPolicy,
    pub stale_settlement: StaleSettlementPolicy,
    /// Maximum age of the latest settlement event (ms) before held risk is
    /// treated as having stale settlement input.
    pub max_settlement_age_ms: i64,
}

impl Default for FuturesRiskPolicy {
    fn default() -> Self {
        Self {
            margin_deficit: MarginDeficitPolicy::ReduceOnly,
            stale_settlement: StaleSettlementPolicy::HaltNewRisk,
            max_settlement_age_ms: 36 * 3_600_000,
        }
    }
}

/// Deterministic controller stance derived from the futures ledger.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "stance")]
pub enum FuturesStance {
    Normal,
    ReduceOnly { reason: String },
    Halt { reason: String },
}

impl FuturesBook {
    /// Evaluate the controller's risk stance for margin deficits, missing
    /// dated margins, and stale settlement inputs.
    pub fn controller_stance(
        &self,
        now_ms: i64,
        policy: &FuturesRiskPolicy,
    ) -> Result<FuturesStance> {
        let report = self.report()?;
        let has_exposure_or_unsettled =
            !report.positions.is_empty() || report.unsettled_realised != Amount::ZERO;
        if has_exposure_or_unsettled {
            let now_day = Timestamp::from_epoch_millis(now_ms)?.ist_date();
            // Count whether any exchange trading session strictly between the
            // latest settlement day and `now_day` went unsettled, or whether
            // wall-clock age exceeded `max_settlement_age_ms` without a
            // weekend/holiday gap.
            let stale = match self.latest_settlement_at_ms() {
                Some(at) if now_ms > at => {
                    let settled_day = Timestamp::from_epoch_millis(at)?.ist_date();
                    let mut missed_session = false;
                    let mut cursor = settled_day.naive_date();
                    while let Some(next) = cursor.succ_opt().filter(|d| *d < now_day.naive_date()) {
                        if self
                            .calendar()
                            .hours(ExchangeDate::from_date(next)?)?
                            .is_some()
                        {
                            missed_session = true;
                            break;
                        }
                        cursor = next;
                    }
                    let same_or_next_day =
                        (now_day.naive_date() - settled_day.naive_date()).num_days() <= 1;
                    missed_session
                        || (same_or_next_day
                            && now_ms.saturating_sub(at) > policy.max_settlement_age_ms)
                }
                _ => false,
            };
            let missing_prior_settlement = self
                .last_event_at_ms()
                .map(|last| {
                    let last_day = Timestamp::from_epoch_millis(last)?.ist_date();
                    Ok::<bool, Box<dyn std::error::Error>>(
                        now_day > last_day && self.has_unsettled_prior_session(last_day),
                    )
                })
                .transpose()?
                .unwrap_or(false);
            if stale || missing_prior_settlement {
                let reason = "futures_settlement_stale".to_owned();
                return Ok(match policy.stale_settlement {
                    StaleSettlementPolicy::HaltNewRisk => FuturesStance::Halt { reason },
                    StaleSettlementPolicy::HoldAndAlert => FuturesStance::ReduceOnly { reason },
                });
            }
        }
        if !report.missing_margin.is_empty() {
            return Ok(FuturesStance::ReduceOnly {
                reason: "futures_margin_unavailable".to_owned(),
            });
        }
        if report.margin_deficit == Some(true) {
            let reason = "futures_margin_deficit".to_owned();
            return Ok(match policy.margin_deficit {
                MarginDeficitPolicy::BlockNewRisk | MarginDeficitPolicy::ReduceOnly => {
                    FuturesStance::ReduceOnly { reason }
                }
                MarginDeficitPolicy::ForceSquareOff => FuturesStance::Halt { reason },
            });
        }
        Ok(FuturesStance::Normal)
    }
}

/// Shared wallet binding a cash+options `Portfolio` and a `FuturesBook` under
/// one total capital budget so cash and options sleeves can never spend
/// reserved futures collateral.
pub struct SharedWallet {
    pub total_capital: Amount,
    pub portfolio: Portfolio,
    pub futures: FuturesBook,
}

impl SharedWallet {
    pub fn new(
        at_ms: i64,
        cash_capital: Money,
        options_capital: Money,
        futures_input: FuturesInput,
    ) -> Result<Self> {
        let futures_capital = futures_input.capital.amount();
        let total_capital = cash_capital
            .amount()
            .checked_add(options_capital.amount())?
            .checked_add(futures_capital)?;
        let mut allocations = Vec::new();
        if cash_capital.amount() > Amount::ZERO {
            allocations.push(Allocation {
                at_ms,
                sleeve: Sleeve::Cash,
                amount: cash_capital.amount(),
                reason: "wallet_init_cash".into(),
            });
        }
        if options_capital.amount() > Amount::ZERO {
            allocations.push(Allocation {
                at_ms,
                sleeve: Sleeve::Options,
                amount: options_capital.amount(),
                reason: "wallet_init_options".into(),
            });
        }
        let portfolio = Portfolio::with_allocations(allocations);
        let futures = FuturesBook::new(futures_input)?;
        Ok(Self {
            total_capital,
            portfolio,
            futures,
        })
    }

    /// Reserved futures collateral that cash and option sleeves cannot touch.
    pub fn reserved_futures_collateral(&self) -> Result<Amount> {
        Ok(self.futures.report()?.reserved.unwrap_or(Amount::ZERO))
    }

    /// Available cash for a spot/option sleeve, strictly bounded by that
    /// sleeve's own allocation (never borrowing from futures collateral).
    pub fn sleeve_available_cash(&self, sleeve: Sleeve) -> Result<Amount> {
        self.portfolio.sleeve_cash(sleeve)
    }

    /// Reconcile the wallet: cash + options cash never includes futures
    /// collateral or reserved margin.
    pub fn verify_collateral_isolation(&self) -> Result<()> {
        let cash_sleeve = self.portfolio.sleeve_cash(Sleeve::Cash)?;
        let options_sleeve = self.portfolio.sleeve_cash(Sleeve::Options)?;
        let spot_cash = cash_sleeve.checked_add(options_sleeve)?;
        if spot_cash != self.portfolio.cash {
            return Err("wallet_sleeve_cash_mismatch".into());
        }
        let futures_report = self.futures.report()?;
        let reserved = futures_report.reserved.unwrap_or(Amount::ZERO);
        if reserved > futures_report.collateral && futures_report.margin_deficit != Some(true) {
            return Err("wallet_futures_margin_inconsistent".into());
        }
        Ok(())
    }
}

/// How a continuous research series stitches across contract rolls.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdjustmentMethod {
    Unadjusted,
    BackAdjusted,
}

/// One dated bar from a single tradable futures contract.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContractBar {
    pub session: ExchangeDate,
    pub contract: String,
    pub expiry: ExchangeDate,
    pub close: Price,
}

/// Recorded roll event in a continuous series.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RollRecord {
    pub session: ExchangeDate,
    pub from_contract: String,
    pub to_contract: String,
    pub price_delta: Amount,
}

/// Recorded provenance for a research-only continuous futures series.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContinuousProvenance {
    pub method: AdjustmentMethod,
    pub roll_days_before_expiry: u32,
    pub contracts_used: Vec<String>,
    pub rolls: Vec<RollRecord>,
    pub series_sha256: String,
    /// Always `false`: a continuous series may support research features,
    /// never execution prices.
    pub execution_eligible: bool,
}

/// One point in the continuous research series.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContinuousBar {
    pub session: ExchangeDate,
    pub source_contract: String,
    pub raw_close: Price,
    pub research_close: Amount,
}

/// Research-only continuous futures series with full provenance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContinuousSeries {
    pub provenance: ContinuousProvenance,
    pub bars: Vec<ContinuousBar>,
}

impl ContinuousSeries {
    /// Refuse any attempt to supply a continuous series as an execution price.
    pub fn execution_price_error(&self) -> &'static str {
        "futures_continuous_series_not_executable"
    }
}

/// Build a deterministic continuous futures series for research features.
///
/// Selects the front contract whose expiry is strictly more than
/// `roll_days_before_expiry` calendar days after `session` (or the nearest
/// non-expired contract when none has more buffer). Back-adjustment shifts
/// prior bars by the roll-day spread so returns stay continuous while raw
/// contract closes remain recorded.
pub fn build_continuous_series(
    bars: &[ContractBar],
    method: AdjustmentMethod,
    roll_days_before_expiry: u32,
) -> Result<ContinuousSeries> {
    if bars.is_empty() {
        return Err("futures_continuous_empty".into());
    }
    let mut by_session: BTreeMap<ExchangeDate, Vec<&ContractBar>> = BTreeMap::new();
    for bar in bars {
        if bar.session <= bar.expiry {
            by_session.entry(bar.session).or_default().push(bar);
        }
    }
    if by_session.is_empty() {
        return Err("futures_continuous_empty".into());
    }

    let mut chosen: Vec<ContinuousBar> = Vec::with_capacity(by_session.len());
    let mut contracts_used: Vec<String> = Vec::new();
    let mut rolls: Vec<RollRecord> = Vec::new();

    for (session, mut day_bars) in by_session {
        day_bars.sort_by_key(|bar| (bar.expiry, bar.contract.as_str()));
        let active = day_bars
            .iter()
            .find(|bar| {
                (bar.expiry.naive_date() - session.naive_date()).num_days()
                    > i64::from(roll_days_before_expiry)
            })
            .or_else(|| day_bars.first())
            .copied()
            .ok_or("futures_continuous_empty")?;

        if let Some((prev_contract, prev_raw_close)) = chosen
            .last()
            .filter(|prev| prev.source_contract != active.contract)
            .map(|prev| (prev.source_contract.clone(), prev.raw_close))
        {
            // Find the old contract's close on this roll session if present,
            // else fall back to the previous session's close.
            let old_close = day_bars
                .iter()
                .find(|bar| bar.contract == prev_contract)
                .map(|bar| bar.close)
                .unwrap_or(prev_raw_close);
            let delta = active.close.amount().checked_sub(old_close.amount())?;
            if method == AdjustmentMethod::BackAdjusted {
                for prior in &mut chosen {
                    prior.research_close = prior.research_close.checked_add(delta)?;
                }
            }
            rolls.push(RollRecord {
                session,
                from_contract: prev_contract,
                to_contract: active.contract.clone(),
                price_delta: delta,
            });
        }

        if contracts_used.last().map(String::as_str) != Some(active.contract.as_str()) {
            contracts_used.push(active.contract.clone());
        }
        chosen.push(ContinuousBar {
            session,
            source_contract: active.contract.clone(),
            raw_close: active.close,
            research_close: active.close.amount(),
        });
    }

    let series_sha256 = crate::replay::digest(&serde_json::to_vec(&(&chosen, &rolls))?);
    Ok(ContinuousSeries {
        provenance: ContinuousProvenance {
            method,
            roll_days_before_expiry,
            contracts_used,
            rolls,
            series_sha256,
            execution_eligible: false,
        },
        bars: chosen,
    })
}
