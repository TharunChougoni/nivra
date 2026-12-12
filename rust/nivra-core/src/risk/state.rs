//! Durable risk state and the loss, drawdown and sleeve evaluation.
//!
//! The portfolio owns one `RiskState` per book and writes it in the same
//! transaction as its fills and position changes. Everything here is a pure
//! function of that state, the policy and the equity the caller derives.

use super::{RiskLatch, RiskMode, RiskPolicy, RiskReason, bps, whole};
use crate::book::RiskScope;
use crate::book::SleeveId;
use crate::execution::Result;
use crate::finance::Amount;
use crate::sleeve::Allocation;
use crate::time::{ExchangeDate, Timestamp};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Book equity as a comparable pair. `realised` is exact from the ledger
/// alone; `marked` needs a mark for every held position.
///
/// The same shape carries a session baseline: the ledger side of the opening
/// book and the marks it was worth at the open. A loss always compares like
/// with like, so a profitable marked carry never reads as a loss once its
/// marks go stale.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Equity {
    /// Cash plus holdings at their entry prices, fees included. Losses that
    /// are already realised show here without any mark.
    pub realised: Amount,
    /// Cash plus holdings at marks, or `None` when the book has no mark to
    /// read. A portfolio fills it from each holding's last mark.
    pub marked: Option<Amount>,
}

impl Equity {
    /// A baseline or a book with nothing held: marks and ledger agree.
    pub fn settled(amount: Amount) -> Self {
        Self {
            realised: amount,
            marked: Some(amount),
        }
    }

    /// The equity a limit tests: marked when complete, else the ledger alone,
    /// so a stale aggregate never trips a marked loss.
    pub fn observed(self) -> Amount {
        self.marked.unwrap_or(self.realised)
    }
}

/// The loss of `book` against `baseline` and the baseline side it was measured
/// from: marked-to-marked when both are marked, else ledger-to-ledger. The
/// comparison never mixes a stale mark with a marked baseline.
fn measured(baseline: Equity, book: Equity) -> Result<(Amount, Amount)> {
    match (baseline.marked, book.marked) {
        (Some(baseline), Some(marked)) => Ok((baseline, baseline.checked_sub(marked)?)),
        _ => Ok((
            baseline.realised,
            baseline.realised.checked_sub(book.realised)?,
        )),
    }
}

/// Whether a report's marked figures covered every held position.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Coverage {
    Complete,
    Degraded,
}

impl Coverage {
    pub fn of(equity: Equity) -> Self {
        if equity.marked.is_some() {
            Self::Complete
        } else {
            Self::Degraded
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Degraded => "degraded",
        }
    }
}

/// What one risk evaluation reports to the operator and the dashboard.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RiskReport {
    pub mode: RiskMode,
    pub coverage: Coverage,
    /// The session baseline the loss was measured from: the ledger side, or
    /// the marks the session opened with when the book is marked.
    pub baseline: Equity,
    pub high_water: Amount,
    /// Session loss below the baseline, floored at zero.
    pub daily_loss: Amount,
    /// Marked loss below the high-water mark, floored at zero. Zero while
    /// coverage is degraded.
    pub drawdown: Amount,
    /// Every active latch, book scope first, then each sleeve.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub latches: Vec<RiskLatch>,
}

/// Durable risk state: baselines, the high-water mark, the reducing latch and
/// the committed-action counters.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RiskState {
    /// Exchange session the baseline and counters belong to.
    pub session: ExchangeDate,
    /// Session opening equity: a fresh book's capital or the carried close,
    /// kept as a comparable pair so a stale mark never reads as a loss.
    pub baseline: Equity,
    /// Highest marked equity seen.
    pub high_water: Amount,
    /// Each sleeve's session opening equity, on the same comparable pair.
    pub sleeve_baselines: BTreeMap<SleeveId, Equity>,
    /// Each sleeve's highest marked equity seen with complete coverage of
    /// that sleeve, the mark its drawdown is measured from.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sleeve_high_water: BTreeMap<SleeveId, Amount>,
    /// Active latches, at most one per scope and reason. A breach sets one;
    /// a daily-loss latch lapses with its session, and only `review_reset`
    /// or a session that resets drawdown clears a drawdown latch. Never a
    /// second persisted halt flag.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub latches: Vec<RiskLatch>,
    /// Committed buy stamps, epoch milliseconds, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub buys: Vec<i64>,
    /// Committed risk-increasing revision stamps.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub revisions: Vec<i64>,
}

impl RiskState {
    /// A fresh state from the opening allocation ledger: the baseline is the
    /// allocated capital, split by sleeve.
    pub fn new(session: ExchangeDate, allocations: &[Allocation]) -> Result<Self> {
        let mut sleeve_baselines = BTreeMap::new();
        for sleeve in SleeveId::ALL {
            let amount = allocations
                .iter()
                .filter(|entry| entry.sleeve == sleeve)
                .try_fold(Amount::ZERO, |sum, entry| -> Result<Amount> {
                    Ok(sum.checked_add(entry.amount)?)
                })?;
            if amount < Amount::ZERO {
                return Err("risk_baseline_negative".into());
            }
            sleeve_baselines.insert(sleeve, Equity::settled(amount));
        }
        let baseline = sleeve_baselines
            .values()
            .try_fold(Amount::ZERO, |sum, equity| -> Result<Amount> {
                Ok(sum.checked_add(equity.realised)?)
            })?;
        let sleeve_high_water = sleeve_baselines
            .iter()
            .map(|(sleeve, equity)| (*sleeve, equity.realised))
            .collect();
        Ok(Self {
            session,
            baseline: Equity::settled(baseline),
            high_water: baseline,
            sleeve_baselines,
            sleeve_high_water,
            latches: Vec::new(),
            buys: Vec::new(),
            revisions: Vec::new(),
        })
    }

    /// A state a running book adopts: the opening is the book as it stands, so
    /// adopting the policy never counts past P&L as this session's loss and
    /// leaves no capital high-water behind.
    pub fn adopted(
        policy: &RiskPolicy,
        session: ExchangeDate,
        opening: Equity,
        sleeves: &BTreeMap<SleeveId, Equity>,
    ) -> Result<Self> {
        let mut state = Self {
            session,
            baseline: opening,
            high_water: opening.observed(),
            sleeve_baselines: BTreeMap::new(),
            sleeve_high_water: BTreeMap::new(),
            latches: Vec::new(),
            buys: Vec::new(),
            revisions: Vec::new(),
        };
        state.open_session(policy, session, opening, sleeves)?;
        Ok(state)
    }

    /// Roll to a new session from the opening book: a fresh book's capital or
    /// the previous close. The daily and sleeve baselines and the counters
    /// start again; an empty `sleeves` map leaves book-level limits only.
    ///
    /// The marked high-water mark carries across the roll unless the policy
    /// resets the drawdown, so a close below the recorded mark is measurable
    /// in the new session even before any latch exists. Each sleeve's
    /// high-water mark carries the same way. A daily-loss latch, book or
    /// sleeve, clears with the session; a drawdown latch stays
    /// unless the policy says a session opens a clean slate.
    pub fn open_session(
        &mut self,
        policy: &RiskPolicy,
        session: ExchangeDate,
        opening: Equity,
        sleeves: &BTreeMap<SleeveId, Equity>,
    ) -> Result<()> {
        if opening.realised < Amount::ZERO
            || opening.marked.is_some_and(|marked| marked < Amount::ZERO)
            || sleeves.values().any(|equity| {
                equity.realised < Amount::ZERO || equity.marked.is_some_and(|m| m < Amount::ZERO)
            })
        {
            return Err("risk_baseline_negative".into());
        }
        let split = sleeves
            .values()
            .try_fold(Amount::ZERO, |sum, equity| -> Result<Amount> {
                Ok(sum.checked_add(equity.realised)?)
            })?;
        if !sleeves.is_empty() {
            // Every sleeve on the same pair as the book: a marked book needs
            // every sleeve marked, and a ledger book needs no sleeve mark.
            let marked =
                sleeves
                    .values()
                    .try_fold(Some(Amount::ZERO), |sum, equity| -> Result<_> {
                        Ok(match (sum, equity.marked) {
                            (Some(sum), Some(marked)) => Some(sum.checked_add(marked)?),
                            _ => None,
                        })
                    })?;
            if split != opening.realised || marked != opening.marked {
                return Err("risk_sleeve_baselines_mismatch".into());
            }
        }
        self.session = session;
        self.baseline = opening;
        // A carried close may not lower the mark a drawdown is measured from.
        self.high_water = if policy.reset_drawdown_on_open {
            opening.observed()
        } else {
            self.high_water.max(opening.marked.unwrap_or(Amount::ZERO))
        };
        for (sleeve, equity) in sleeves {
            let mark = if policy.reset_drawdown_on_open {
                equity.observed()
            } else {
                self.sleeve_high_water
                    .get(sleeve)
                    .copied()
                    .unwrap_or(Amount::ZERO)
                    .max(equity.marked.unwrap_or(equity.realised))
            };
            self.sleeve_high_water.insert(*sleeve, mark);
        }
        self.sleeve_baselines = sleeves.clone();
        self.buys.clear();
        self.revisions.clear();
        self.latches
            .retain(|latch| latch.reason == RiskReason::Drawdown && !policy.reset_drawdown_on_open);
        Ok(())
    }

    /// Move capital in (positive) or out (negative) after the book recorded
    /// the transfer. Both sides of the baseline, the sleeve baseline and the
    /// high-water mark move with it, so a transfer is never counted as profit
    /// or loss. Nothing changes when the move would take a baseline below zero.
    pub fn transfer(&mut self, sleeve: SleeveId, amount: Amount) -> Result<()> {
        let baseline = moved(self.baseline, amount)?;
        let high_water = self.high_water.checked_add(amount)?;
        let sleeve_baseline = moved(
            self.sleeve_baselines
                .get(&sleeve)
                .copied()
                .unwrap_or_else(|| Equity::settled(Amount::ZERO)),
            amount,
        )?;
        if baseline.realised < Amount::ZERO
            || sleeve_baseline.realised < Amount::ZERO
            || high_water < Amount::ZERO
        {
            return Err("risk_baseline_negative".into());
        }
        let sleeve_high_water = self
            .sleeve_high_water
            .get(&sleeve)
            .copied()
            .unwrap_or(Amount::ZERO)
            .checked_add(amount)?;
        self.baseline = baseline;
        self.high_water = high_water;
        self.sleeve_baselines.insert(sleeve, sleeve_baseline);
        self.sleeve_high_water
            .insert(sleeve, sleeve_high_water.max(Amount::ZERO));
        Ok(())
    }

    /// Evaluate the losses and latch every new breach, each in its own
    /// scope. `halted` is the existing halt authority's answer, which the
    /// reported mode is derived from.
    pub fn evaluate(
        &mut self,
        policy: &RiskPolicy,
        halted: bool,
        book: Equity,
        sleeves: &BTreeMap<SleeveId, Equity>,
        now: i64,
    ) -> Result<RiskReport> {
        self.prune(policy, now)?;
        // A marked high-water mark needs a mark for every holding.
        if let Some(marked) = book.marked {
            self.high_water = self.high_water.max(marked);
        }
        for (sleeve, equity) in sleeves {
            if let Some(marked) = equity.marked {
                let mark = self.sleeve_high_water.entry(*sleeve).or_insert(marked);
                *mark = (*mark).max(marked);
            }
        }
        let report = self.report_at(halted, book, self.high_water)?;
        for latch in self.breaches(
            policy,
            book,
            sleeves,
            now,
            report.daily_loss,
            report.drawdown,
        )? {
            if !self.has(latch.scope, latch.reason) {
                self.latches.push(latch);
            }
        }
        self.latches
            .sort_by_key(|latch| (latch.scope, latch.reason));
        Ok(RiskReport {
            mode: RiskMode::of(halted, &self.latches),
            latches: self.latches.clone(),
            ..report
        })
    }

    /// Whether a latch of `reason` holds `scope`.
    pub fn has(&self, scope: RiskScope, reason: RiskReason) -> bool {
        self.latches
            .iter()
            .any(|latch| latch.scope == scope && latch.reason == reason)
    }

    /// The first latch that refuses a buy by `sleeve`, book scope first.
    pub fn blocking(&self, sleeve: SleeveId) -> Option<&RiskLatch> {
        self.latches.iter().find(|latch| latch.blocks(sleeve))
    }

    /// Read-only risk telemetry at `book` without mutating baselines or
    /// inventing a new latch.
    pub fn report(&self, halted: bool, book: Equity) -> Result<RiskReport> {
        let high_water = book
            .marked
            .map_or(self.high_water, |marked| self.high_water.max(marked));
        self.report_at(halted, book, high_water)
    }

    fn report_at(&self, halted: bool, book: Equity, high_water: Amount) -> Result<RiskReport> {
        let daily_loss = measured(self.baseline, book)?.1.max(Amount::ZERO);
        let drawdown = book
            .marked
            .map(|marked| high_water.checked_sub(marked))
            .transpose()?
            .unwrap_or(Amount::ZERO)
            .max(Amount::ZERO);
        Ok(RiskReport {
            mode: RiskMode::of(halted, &self.latches),
            coverage: Coverage::of(book),
            baseline: self.baseline,
            high_water,
            daily_loss,
            drawdown,
            latches: self.latches.clone(),
        })
    }

    /// Clear the latch after a reviewed reset. The current book becomes the
    /// new baseline and high-water mark, so recovery is an explicit act.
    pub fn review_reset(
        &mut self,
        book: Equity,
        sleeves: &BTreeMap<SleeveId, Equity>,
    ) -> Result<()> {
        self.baseline = book;
        self.high_water = book.marked.unwrap_or(book.realised);
        for (sleeve, equity) in sleeves {
            self.sleeve_baselines.insert(*sleeve, *equity);
            self.sleeve_high_water
                .insert(*sleeve, equity.marked.unwrap_or(equity.realised));
        }
        self.latches.clear();
        Ok(())
    }

    /// Every limit this evaluation breaches: the book's daily loss and
    /// drawdown, then each sleeve's. A sleeve without a session loss limit
    /// (cash swing) is measured on drawdown alone.
    fn breaches(
        &self,
        policy: &RiskPolicy,
        book: Equity,
        sleeves: &BTreeMap<SleeveId, Equity>,
        now: i64,
        daily_loss: Amount,
        drawdown: Amount,
    ) -> Result<Vec<RiskLatch>> {
        let latch = |scope, reason, loss, limit| RiskLatch {
            scope,
            reason,
            at_ms: now,
            loss,
            limit,
        };
        let mut breaches = Vec::new();
        let (measured_baseline, _) = measured(self.baseline, book)?;
        if measured_baseline > Amount::ZERO {
            let limit = bps(measured_baseline, whole(policy.daily_loss_bps))?;
            if daily_loss > limit {
                breaches.push(latch(
                    RiskScope::Book,
                    RiskReason::DailyLoss,
                    daily_loss,
                    limit,
                ));
            }
        }
        if book.marked.is_some() && self.high_water > Amount::ZERO {
            let limit = bps(self.high_water, whole(policy.drawdown_bps))?;
            if drawdown > limit {
                breaches.push(latch(
                    RiskScope::Book,
                    RiskReason::Drawdown,
                    drawdown,
                    limit,
                ));
            }
        }
        for sleeve in SleeveId::ALL {
            let Some(equity) = sleeves.get(&sleeve) else {
                continue;
            };
            let scope = RiskScope::Sleeve(sleeve);
            if let Some((loss, limit)) = self.sleeve_loss(policy, sleeve, *equity)?
                && loss > limit
            {
                breaches.push(latch(scope, RiskReason::DailyLoss, loss, limit));
            }
            if let (Some(points), Some(marked), Some(high)) = (
                policy.sleeves.drawdown_bps(sleeve),
                equity.marked,
                self.sleeve_high_water.get(&sleeve),
            ) && *high > Amount::ZERO
            {
                let loss = high.checked_sub(marked)?.max(Amount::ZERO);
                let limit = bps(*high, whole(points))?;
                if loss > limit {
                    breaches.push(latch(scope, RiskReason::Drawdown, loss, limit));
                }
            }
        }
        Ok(breaches)
    }

    /// One sleeve's loss this session and its daily loss limit, as its latch
    /// measures them. `None` when the sleeve has no session loss limit or no
    /// positive baseline to measure against.
    fn sleeve_loss(
        &self,
        policy: &RiskPolicy,
        sleeve: SleeveId,
        equity: Equity,
    ) -> Result<Option<(Amount, Amount)>> {
        let (Some(points), Some(baseline)) = (
            policy.sleeves.loss_bps(sleeve),
            self.sleeve_baselines.get(&sleeve),
        ) else {
            return Ok(None);
        };
        Ok(SleeveSessionLoss::measure(*baseline, equity, points)?
            .map(|loss| (loss.loss, loss.limit)))
    }

    /// What `sleeve` may still lose this session before its daily loss latch
    /// fires: the limit less the loss so far, floored at zero. `None` where
    /// no daily loss latch can fire.
    pub fn sleeve_loss_room(
        &self,
        policy: &RiskPolicy,
        sleeve: SleeveId,
        equity: Equity,
    ) -> Result<Option<Amount>> {
        self.sleeve_loss(policy, sleeve, equity)?
            .map(|(loss, limit)| SleeveSessionLoss { loss, limit }.room())
            .transpose()
    }

    /// Counted actions inside the rate window, from this state's session.
    pub(super) fn counted(&self, stamps: &[i64], window_ms: i64, now: i64) -> usize {
        stamps
            .iter()
            .filter(|at| **at <= now && now - **at <= window_ms)
            .count()
    }

    /// Drop stamps from another session or outside the longest window, so the
    /// persisted counters stay bounded.
    pub(super) fn prune(&mut self, policy: &RiskPolicy, now: i64) -> Result<()> {
        let longest = policy.buys.window_ms.max(policy.revisions.window_ms);
        for stamps in [&mut self.buys, &mut self.revisions] {
            let mut kept = Vec::with_capacity(stamps.len());
            for &at in stamps.iter() {
                let session = Timestamp::from_epoch_millis(at)?.ist_date();
                if session == self.session && at <= now && now - at <= longest {
                    kept.push(at);
                }
            }
            *stamps = kept;
        }
        Ok(())
    }
}

/// One sleeve's loss this session and the daily loss limit its latch fires
/// above. The live book and the option evidence replay both measure it here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SleeveSessionLoss {
    /// The loss below the session baseline, floored at zero.
    pub loss: Amount,
    pub limit: Amount,
}

impl SleeveSessionLoss {
    /// The loss of `equity` against the sleeve's session `baseline`, like with
    /// like, and `loss_bps` of that baseline as the limit. `None` without a
    /// positive baseline to measure against.
    pub fn measure(baseline: Equity, equity: Equity, loss_bps: u32) -> Result<Option<Self>> {
        let (measured_baseline, loss) = measured(baseline, equity)?;
        if measured_baseline <= Amount::ZERO {
            return Ok(None);
        }
        Ok(Some(Self {
            loss: loss.max(Amount::ZERO),
            limit: bps(measured_baseline, whole(loss_bps))?,
        }))
    }

    /// What the sleeve may still lose before its latch fires, floored at zero.
    pub fn room(self) -> Result<Amount> {
        Ok(self.limit.checked_sub(self.loss)?.max(Amount::ZERO))
    }

    /// Whether the daily loss latch fires.
    pub fn breached(self) -> bool {
        self.loss > self.limit
    }
}

/// Both sides of an equity pair moved by `amount`.
fn moved(equity: Equity, amount: Amount) -> Result<Equity> {
    Ok(Equity {
        realised: equity.realised.checked_add(amount)?,
        marked: equity
            .marked
            .map(|marked| marked.checked_add(amount))
            .transpose()?,
    })
}
