//! Scoped risk latches. A latch blocks new purchases in its scope and never
//! blocks a sale: an exit is always allowed so a latched sleeve can go flat.

use super::{BookError, BookResult, SleeveId, named_enum};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// What a latch covers: the whole book or one sleeve.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskScope {
    Book,
    Sleeve(SleeveId),
}

impl RiskScope {
    /// The store's `scope` column: `book` or the sleeve's name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Book => "book",
            Self::Sleeve(sleeve) => sleeve.as_str(),
        }
    }

    pub fn parse(text: &str) -> BookResult<Self> {
        match text {
            "book" => Ok(Self::Book),
            sleeve => sleeve
                .parse()
                .map(Self::Sleeve)
                .map_err(|_| BookError("risk_scope_unknown")),
        }
    }

    fn covers(self, sleeve: SleeveId) -> bool {
        match self {
            Self::Book => true,
            Self::Sleeve(own) => own == sleeve,
        }
    }
}

named_enum!(
    /// Why purchases stopped.
    LatchKind, "latch_kind_unknown" {
        DailyLoss => "daily_loss",
        Drawdown => "drawdown",
        Operator => "operator",
        StuckPosition => "stuck_position",
    }
);

/// One active latch. A daily-loss latch belongs to one session and lapses
/// with it; every other kind holds until it is cleared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskLatch {
    pub scope: RiskScope,
    pub kind: LatchKind,
    pub session: Option<NaiveDate>,
    pub latched_ms: i64,
    pub reason: String,
}

impl RiskLatch {
    pub fn new(
        scope: RiskScope,
        kind: LatchKind,
        session: Option<NaiveDate>,
        latched_ms: i64,
        reason: String,
    ) -> BookResult<Self> {
        let latch = Self {
            scope,
            kind,
            session,
            latched_ms,
            reason,
        };
        latch.validate()?;
        Ok(latch)
    }

    pub fn validate(&self) -> BookResult<()> {
        if let RiskScope::Sleeve(sleeve) = self.scope
            && self.kind == LatchKind::DailyLoss
            && !sleeve.allows_daily_loss_latch()
        {
            return Err(BookError("swing_daily_loss_latch_forbidden"));
        }
        if (self.kind == LatchKind::DailyLoss) != self.session.is_some() {
            return Err(BookError("latch_session_invalid"));
        }
        Ok(())
    }

    pub fn key(&self) -> LatchKey {
        (self.scope, self.kind, self.session)
    }

    fn active(&self, session: NaiveDate) -> bool {
        self.session.is_none_or(|own| own == session)
    }
}

pub type LatchKey = (RiskScope, LatchKind, Option<NaiveDate>);

/// Every latch the book holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RiskState {
    latches: BTreeMap<LatchKey, RiskLatch>,
}

impl RiskState {
    /// Insert or replace the latch with the same scope, kind and session.
    pub fn latch(&mut self, latch: RiskLatch) -> BookResult<()> {
        latch.validate()?;
        self.latches.insert(latch.key(), latch);
        Ok(())
    }

    pub fn clear(&mut self, key: LatchKey) -> Option<RiskLatch> {
        self.latches.remove(&key)
    }

    pub fn latches(&self) -> impl Iterator<Item = &RiskLatch> {
        self.latches.values()
    }

    pub fn has(&self, scope: RiskScope, kind: LatchKind) -> bool {
        self.latches
            .values()
            .any(|latch| latch.scope == scope && latch.kind == kind)
    }

    /// Whether `sleeve` may open or add to a position in `session`. A book
    /// latch blocks every sleeve; a sleeve latch blocks only its own.
    pub fn can_buy(&self, sleeve: SleeveId, session: NaiveDate) -> Result<(), &'static str> {
        match self
            .latches
            .values()
            .find(|latch| latch.scope.covers(sleeve) && latch.active(session))
        {
            None => Ok(()),
            Some(latch) if latch.scope == RiskScope::Book => Err("book_risk_latched"),
            Some(_) => Err("sleeve_risk_latched"),
        }
    }
}
