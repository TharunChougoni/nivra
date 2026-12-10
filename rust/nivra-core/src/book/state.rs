//! The whole book: three sleeves, their latches and the options authority,
//! and the session-level transitions that span sleeves.

use super::ledger::credit;
use super::{
    Applied, AuthorityChange, Availability, BookError, BookResult, CashEntry, CashKind,
    CorporateAction, EventRecord, Fill, LatchKind, OptionsAuthority, PositionEvent, Product,
    RiskLatch, RiskScope, RiskState, SleeveBook, SleeveId, SleeveMut, SlotSchedule,
};
use crate::finance::CostStack;
use chrono::NaiveDate;
use std::collections::BTreeMap;

/// The whole book: three sleeves, their latches and the options authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookState {
    session: NaiveDate,
    sleeves: BTreeMap<SleeveId, SleeveBook>,
    risk: RiskState,
    authority: OptionsAuthority,
}

impl BookState {
    /// A new book funded per sleeve, and the capital entries that fund it.
    pub fn open(
        session: NaiveDate,
        capitals: &BTreeMap<SleeveId, i64>,
    ) -> BookResult<(Self, Vec<CashEntry>)> {
        if SleeveId::ALL
            .iter()
            .any(|sleeve| !capitals.contains_key(sleeve))
            || capitals.values().any(|paise| *paise < 0)
        {
            return Err(BookError("sleeve_capital_invalid"));
        }
        let mut book = Self {
            session,
            sleeves: SleeveId::ALL
                .iter()
                .map(|id| (*id, SleeveBook::default()))
                .collect(),
            risk: RiskState::default(),
            authority: OptionsAuthority::START,
        };
        let mut entries = Vec::new();
        for (sleeve, paise) in capitals {
            let cash = &mut book.sleeves.get_mut(sleeve).expect("every sleeve").cash;
            credit(
                cash,
                *sleeve,
                CashKind::Capital,
                Availability::Settled,
                *paise,
                &mut entries,
            )?;
        }
        Ok((book, entries))
    }

    /// Rebuild a book from stored parts, refusing any part that breaks a
    /// ledger invariant.
    pub fn from_parts(
        session: NaiveDate,
        sleeves: BTreeMap<SleeveId, SleeveBook>,
        risk: RiskState,
        authority: OptionsAuthority,
    ) -> BookResult<Self> {
        if sleeves.len() != SleeveId::ALL.len() {
            return Err(BookError("sleeve_missing"));
        }
        for (id, sleeve) in &sleeves {
            sleeve.validate(*id)?;
        }
        Ok(Self {
            session,
            sleeves,
            risk,
            authority,
        })
    }

    pub fn session(&self) -> NaiveDate {
        self.session
    }

    pub fn sleeve(&self, id: SleeveId) -> &SleeveBook {
        &self.sleeves[&id]
    }

    pub fn sleeves(&self) -> impl Iterator<Item = (SleeveId, &SleeveBook)> {
        self.sleeves.iter().map(|(id, book)| (*id, book))
    }

    pub fn risk(&self) -> &RiskState {
        &self.risk
    }

    pub fn risk_mut(&mut self) -> &mut RiskState {
        &mut self.risk
    }

    pub fn authority(&self) -> OptionsAuthority {
        self.authority
    }

    pub fn sleeve_mut(&mut self, id: SleeveId) -> SleeveMut<'_> {
        SleeveMut {
            id,
            session: self.session,
            book: self.sleeves.get_mut(&id).expect("every sleeve"),
        }
    }

    pub fn apply_fill(&mut self, fill: &Fill, costs: &CostStack) -> BookResult<Applied> {
        self.sleeve_mut(fill.sleeve).apply_fill(fill, costs)
    }

    pub fn apply_position_event(&mut self, record: &EventRecord) -> BookResult<Vec<CashEntry>> {
        self.sleeve_mut(record.sleeve).apply_position_event(record)
    }

    /// Promote every buy-only bucket that settles on or before `session`.
    pub fn settle_cash_for_session(&mut self, session: NaiveDate) -> Vec<CashEntry> {
        let mut entries = Vec::new();
        for (id, sleeve) in &mut self.sleeves {
            let due: Vec<_> = sleeve
                .cash
                .buy_only_paise
                .range(..=session)
                .map(|(date, paise)| (*date, *paise))
                .collect();
            for (settles_on, paise) in due {
                sleeve.cash.buy_only_paise.remove(&settles_on);
                sleeve.cash.settled_paise += paise;
                entries.push(CashEntry {
                    sleeve: *id,
                    kind: CashKind::Settle,
                    availability: Availability::BuyOnly { settles_on },
                    delta_paise: -paise,
                });
                entries.push(CashEntry {
                    sleeve: *id,
                    kind: CashKind::Settle,
                    availability: Availability::Settled,
                    delta_paise: paise,
                });
            }
        }
        entries
    }

    /// Whether the book may leave its session: no MIS lot anywhere, and the
    /// options sleeve flat or latched as stuck.
    pub fn rollover_ready(&self) -> BookResult<()> {
        if self.sleeves.values().any(|sleeve| {
            sleeve
                .positions
                .keys()
                .any(|(product, _)| *product == Product::Mis)
        }) {
            return Err(BookError("rollover_mis_open"));
        }
        if !self.options_flat()
            && !self.risk.has(
                RiskScope::Sleeve(SleeveId::Options),
                LatchKind::StuckPosition,
            )
        {
            return Err(BookError("rollover_options_open"));
        }
        Ok(())
    }

    /// Start `session`: settle what is due, forget today's intraday units and
    /// reset the options authority to a fresh idle generation.
    pub fn start_session(&mut self, session: NaiveDate) -> BookResult<Vec<CashEntry>> {
        if session <= self.session {
            return Err(BookError("session_not_after_current"));
        }
        let entries = self.settle_cash_for_session(session);
        for sleeve in self.sleeves.values_mut() {
            for lot in sleeve.positions.values_mut() {
                lot.day_units = 0;
            }
        }
        self.session = session;
        self.authority = self.authority.next_session();
        Ok(entries)
    }

    /// One record per sleeve holding the action's symbol, in sleeve order.
    pub fn corporate_records(
        &self,
        action: &CorporateAction,
        at_ms: i64,
    ) -> BookResult<Vec<EventRecord>> {
        if !matches!(
            action.event,
            PositionEvent::Split { .. }
                | PositionEvent::Bonus { .. }
                | PositionEvent::Dividend { .. }
        ) || action.action_id.is_empty()
        {
            return Err(BookError("corporate_action_invalid"));
        }
        Ok(self
            .sleeves
            .iter()
            .filter(|(_, sleeve)| sleeve.holdings(action.event.symbol()).next().is_some())
            .map(|(id, _)| EventRecord {
                event_id: format!("{}:{}", action.action_id, id.as_str()),
                sleeve: *id,
                session: self.session,
                at_ms,
                event: action.event.clone(),
            })
            .collect())
    }

    pub fn options_flat(&self) -> bool {
        self.sleeve(SleeveId::Options).is_flat()
    }

    /// Move the options authority to `minute`. A position that becomes
    /// stuck latches the options sleeve in the same step.
    pub fn advance_options(
        &mut self,
        schedule: &SlotSchedule,
        minute: u32,
        now_ms: i64,
    ) -> BookResult<AuthorityChange> {
        let before = self.authority;
        let after = before.advance(schedule, minute, now_ms, self.options_flat());
        let change = AuthorityChange { before, after };
        if change.became_stuck() {
            self.risk.latch(RiskLatch::new(
                RiskScope::Sleeve(SleeveId::Options),
                LatchKind::StuckPosition,
                None,
                now_ms,
                "options_position_outlived_slot".into(),
            )?)?;
        }
        self.authority = after;
        Ok(change)
    }

    /// Replace the options authority, as the store loads it.
    pub fn set_authority(&mut self, authority: OptionsAuthority) {
        self.authority = authority;
    }
}
