//! The portfolio's side of the paper risk contract: the book view the policy
//! reads, admission at the execution gate, the session roll and the atomic
//! capital move.
//!
//! The policy is runtime-only and explicit. `risk_policy: None` is the legacy
//! gate with no risk limits: a historical replay that names no policy keeps its
//! declared semantics and a byte-identical book. The durable state lives in
//! `Portfolio::risk`, so the latch, the baselines and the counters commit in the
//! same transaction as the fills and position changes.

use super::{ExitIntent, Portfolio, Quote, Result};
use crate::book::{RiskScope, SleeveId};
use crate::finance::{Amount, Price};
use crate::risk::{
    Equity, Revision, RiskAction, RiskBook, RiskMode, RiskPolicy, RiskRefusal, RiskReport,
    RiskState, revision, trailed_stop,
};
use crate::sleeve::Allocation;
use crate::time::ExchangeDate;
use std::collections::BTreeMap;

/// The book's equity as it stands: the ledger side exact and the marked side
/// from each position's recorded mark, fresh or not. A risk session opens on
/// this and a reviewed reset moves the baselines to it; neither is a gate
/// quote, so a stale mark never changes what the book was worth.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BookEquity {
    pub book: Equity,
    pub sleeves: BTreeMap<SleeveId, Equity>,
}

impl Portfolio {
    /// The public paper mode: the existing halt authority first, then the
    /// durable reducing latch.
    pub fn risk_mode(&self) -> RiskMode {
        RiskMode::of(
            self.halted,
            self.risk
                .as_ref()
                .map_or(&[], |state| state.latches.as_slice()),
        )
    }

    /// Attach the runtime risk policy and open its state for `session` from
    /// this book as carried. Re-attaching keeps a state the book already holds.
    pub fn attach_risk(&mut self, policy: RiskPolicy, session: ExchangeDate) -> Result<()> {
        policy.validate()?;
        self.risk_policy = Some(policy);
        self.risk_open(session)
    }

    /// Append a capital allocation and move the risk baselines with it in one
    /// call, so a transfer never reads as profit or loss. A refused move leaves
    /// the book and the ledger untouched.
    pub fn allocate(&mut self, allocation: Allocation) -> Result<()> {
        if allocation.amount <= Amount::ZERO || allocation.reason.is_empty() {
            return Err("invalid_allocation".into());
        }
        let mut next = self.clone();
        if let Some(state) = next.risk.as_mut() {
            state.transfer(allocation.sleeve, allocation.amount)?;
        }
        next.allocations.push(allocation.clone());
        next.cash = next.cash.checked_add(allocation.amount)?;
        next.reconcile()?;
        *self = next;
        Ok(())
    }

    /// Open the risk session for `session` from the book as carried. A fresh
    /// book takes its capital, a carried book its close, and a book that adopts
    /// the policy late takes the book as it stands rather than counting past
    /// P&L as this session's loss.
    pub(crate) fn risk_open(&mut self, session: ExchangeDate) -> Result<()> {
        let Some(policy) = self.risk_policy.clone() else {
            return Ok(());
        };
        if self
            .risk
            .as_ref()
            .is_some_and(|state| state.session == session)
        {
            return Ok(());
        }
        let opening = self.book_equity()?;
        let mut state = match self.risk.take() {
            Some(state) => state,
            // A book that adopts the policy now opens on the book as it stands.
            None => {
                let state = RiskState::adopted(&policy, session, opening.book, &opening.sleeves)?;
                self.risk = Some(state);
                return Ok(());
            }
        };
        let outcome = state.open_session(&policy, session, opening.book, &opening.sleeves);
        self.risk = Some(state);
        outcome
    }

    /// The book's equity as it stands, both ways, with marks as carried. A
    /// reviewed reset moves the risk baselines to this, never to a gate quote.
    pub fn book_equity(&self) -> Result<BookEquity> {
        Ok(BookEquity {
            book: Equity {
                realised: self.cash.checked_add(self.exposure()?)?,
                marked: Some(self.equity()?),
            },
            sleeves: SleeveId::ALL
                .into_iter()
                .map(|sleeve| {
                    Ok((
                        sleeve,
                        Equity {
                            realised: self.sleeve_realised_equity(sleeve)?,
                            marked: Some(self.sleeve_equity(sleeve)?),
                        },
                    ))
                })
                .collect::<Result<BTreeMap<_, _>>>()?,
        })
    }

    /// The book's equity both ways for the risk gate: `realised` exact from the
    /// ledger, `marked` only while every held mark is fresh enough for the
    /// policy. A stale aggregate never values the book.
    pub fn risk_equity(&self, policy: &RiskPolicy, now: i64) -> Result<Equity> {
        let marked = self
            .marks_fresh(now, policy.quote_limit_ms())
            .then(|| self.equity())
            .transpose()?;
        Ok(Equity {
            realised: self.cash.checked_add(self.exposure()?)?,
            marked,
        })
    }

    /// Each sleeve's equity on the same pair as [`Self::risk_equity`].
    pub fn risk_sleeves(
        &self,
        policy: &RiskPolicy,
        now: i64,
    ) -> Result<BTreeMap<SleeveId, Equity>> {
        SleeveId::ALL
            .into_iter()
            .map(|sleeve| {
                let marked = self
                    .sleeve_marks_fresh(sleeve, now, policy.quote_limit_ms())
                    .then(|| self.sleeve_equity(sleeve))
                    .transpose()?;
                Ok((
                    sleeve,
                    Equity {
                        realised: self.sleeve_realised_equity(sleeve)?,
                        marked,
                    },
                ))
            })
            .collect()
    }

    /// The book view one admission reads, on one basis: marked when every held
    /// mark is fresh, else the exact ledger.
    pub(super) fn risk_book(&self, policy: &RiskPolicy, now: i64) -> Result<RiskBook> {
        let equity = self.risk_equity(policy, now)?;
        let marked = equity.marked.is_some();
        let held = self.positions.values().try_fold(
            BTreeMap::new(),
            |mut held, position| -> Result<_> {
                let price = if marked {
                    position.mark
                } else {
                    position.entry
                };
                held.insert(
                    position.instrument.key.clone(),
                    price
                        .amount()
                        .checked_mul(Amount::from_unsigned(position.units))?,
                );
                Ok(held)
            },
        )?;
        Ok(RiskBook { equity, held })
    }

    /// Admit one action against the attached policy. `None` means no policy is
    /// attached, so the legacy gate applies and no limit is checked — except a
    /// latch the book loaded from an earlier session, which still refuses new
    /// risk until the host re-attaches the policy that owns it.
    pub(super) fn risk_admit(
        &self,
        action: &RiskAction<'_>,
        now: i64,
    ) -> Result<Option<std::result::Result<(), RiskRefusal>>> {
        let Some(policy) = self.risk_policy.as_ref() else {
            let sleeve = match action {
                RiskAction::Buy { sleeve, .. } | RiskAction::Raise { sleeve, .. } => *sleeve,
                RiskAction::Tighten | RiskAction::Exit => return Ok(None),
            };
            return Ok(self
                .risk
                .as_ref()
                .and_then(|state| state.blocking(sleeve))
                .map(|latch| {
                    Err(match latch.scope {
                        RiskScope::Book => RiskRefusal::Reducing,
                        RiskScope::Sleeve(_) => RiskRefusal::SleeveReducing,
                    })
                }));
        };
        let state = self.risk.as_ref().ok_or("risk_state_missing")?;
        let book = self.risk_book(policy, now)?;
        Ok(Some(state.admit(policy, action, &book.view(), now)?))
    }

    /// Record one committed action. One order is one action, however many
    /// price levels it filled, so a caller records once per order.
    pub(super) fn risk_record(&mut self, action: &RiskAction<'_>, now: i64) -> Result<()> {
        if let Some(policy) = self.risk_policy.clone()
            && let Some(state) = self.risk.as_mut()
        {
            state.record(&policy, action, now)?;
        }
        Ok(())
    }

    /// Refresh the durable high-water mark and latch from the book at `now`.
    pub fn risk_evaluate(&mut self, now: i64) -> Result<()> {
        let Some(policy) = self.risk_policy.clone() else {
            return Ok(());
        };
        let equity = self.risk_equity(&policy, now)?;
        let sleeves = self.risk_sleeves(&policy, now)?;
        let halted = self.halted;
        let state = self.risk.as_mut().ok_or("risk_state_missing")?;
        let report = state.evaluate(&policy, halted, equity, &sleeves, now)?;
        self.risk_report = Some(report);
        Ok(())
    }

    /// Read-only risk report at `now` from `Portfolio::risk_mode()`,
    /// `Portfolio::risk_equity()`, and `Coverage`, never mutating state or
    /// fabricating a new latch. Returns `None` when risk is not attached.
    pub fn risk_snapshot(&self, now: i64) -> Result<Option<RiskReport>> {
        let Some(state) = self.risk.as_ref() else {
            return Ok(self.risk_report.clone().map(|report| RiskReport {
                mode: self.risk_mode(),
                ..report
            }));
        };
        let equity = match self.risk_policy.as_ref() {
            Some(policy) => self.risk_equity(policy, now)?,
            None => Equity {
                realised: self.cash.checked_add(self.exposure()?)?,
                marked: self
                    .positions
                    .is_empty()
                    .then(|| self.equity())
                    .transpose()?,
            },
        };
        let report = state.report(self.halted, equity)?;
        debug_assert_eq!(report.mode, self.risk_mode());
        Ok(Some(report))
    }

    /// Ratchet each held stop to the policy's trail from a fresh bid. A stop
    /// only ever moves up, and only inside a valid exit intent.
    pub(super) fn trail_stops(&mut self, now: i64, quotes: &BTreeMap<String, Quote>) -> Result<()> {
        let Some(policy) = self.risk_policy.clone().filter(|p| p.trail_bps.is_some()) else {
            return Ok(());
        };
        for position in self.positions.values_mut() {
            if position.exit_trigger.is_some() {
                continue;
            }
            let tick = position.instrument.tick;
            let quote = quotes.get(&position.instrument.key);
            let Some(intent) = position.exit_intent.as_mut() else {
                continue;
            };
            let Some(stop) = trailed_stop(&policy, intent.stop, quote, now, tick)? else {
                continue;
            };
            let candidate = ExitIntent {
                stop: Some(stop),
                ..intent.clone()
            };
            if candidate.valid_for(tick) {
                intent.stop = Some(stop);
            }
        }
        Ok(())
    }

    fn marks_fresh(&self, now: i64, limit_ms: i64) -> bool {
        self.positions
            .values()
            .all(|position| fresh_mark(position.marked_at, now, limit_ms))
    }

    fn sleeve_marks_fresh(&self, sleeve: SleeveId, now: i64, limit_ms: i64) -> bool {
        self.positions
            .values()
            .filter(|position| position.sleeve == sleeve)
            .all(|position| fresh_mark(position.marked_at, now, limit_ms))
    }
}

/// A mark inside the allowed age at `now`.
fn fresh_mark(marked_at: i64, now: i64, limit_ms: i64) -> bool {
    now >= marked_at && now - marked_at <= limit_ms
}

/// The action a revision of a held exit intent commits, or `None` when it
/// changes neither a stop nor an exit time and so is not an action at all.
pub(super) fn revision_action<'a>(
    sleeve: SleeveId,
    key: &'a str,
    previous: &ExitIntent,
    merged: &ExitIntent,
    mark: Price,
) -> Option<RiskAction<'a>> {
    match revision(previous, merged) {
        Revision::Raise => Some(RiskAction::Raise {
            sleeve,
            key,
            units: 0,
            price: merged.stop.or(previous.stop).unwrap_or(mark),
        }),
        Revision::Tighten => Some(RiskAction::Tighten),
        Revision::Unchanged => None,
    }
}
