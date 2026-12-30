//! The v2 paper book: three sleeves that share one account but never one lot.
//!
//! Every type here is pure. `nivra-store::book_store` persists the same shapes
//! in `paper.sqlite`; the engine decides what to trade. Money is whole paise
//! (`i64`), quantities are whole units (`u64`), sessions are exchange dates.
//! A sleeve's positions are keyed by `(Product, symbol)`, so an MIS lot and a
//! CNC lot of one NSE_EQ symbol stay separate even inside one sleeve, and
//! another sleeve's lot of that symbol is unreachable through [`SleeveMut`].

use crate::market::Segment;
use serde::{Deserialize, Serialize};
use std::fmt;

mod ledger;
mod reconcile;
mod risk;
mod slots;
mod state;
mod swing;
#[cfg(test)]
mod tests;

pub use ledger::{
    Applied, CashEntry, CashKind, CorporateAction, EventRecord, Fill, FillSide, Mark, Position,
    PositionEvent, SleeveBook, SleeveCash, SleeveMut,
};
pub use reconcile::{LogEntry, Opening, reconcile_from_logs};
pub use risk::{LatchKind, RiskLatch, RiskScope, RiskState};
pub use slots::{
    AuthorityChange, OptionsAuthority, SessionSlot, SlotPhase, SlotSchedule, SlotWindow,
};
pub use state::BookState;
pub use swing::{
    PROTECTIVE_SWING_PLAN, SwingOpenResult, SwingOpenRun, SwingOrder, SwingOrderState, SwingPlan,
    SwingRebalanceOrder, SwingRebalancePlan, SwingRebalanceState, SwingTrackingDiff,
    evaluate_swing_shortfall, protective_swing_plan, reconcile_swing_holdings, simulate_swing_open,
};

/// A bounded snake_case failure code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BookError(pub &'static str);

impl fmt::Display for BookError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for BookError {}

impl From<crate::finance::FinancialError> for BookError {
    fn from(error: crate::finance::FinancialError) -> Self {
        Self(error.code())
    }
}

pub type BookResult<T> = Result<T, BookError>;

/// Declares a closed enum with one stable snake_case name per variant, so
/// the store, the dashboard and the models all spell it the same way.
macro_rules! named_enum {
    ($(#[$meta:meta])* $name:ident, $error:literal { $($variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name { $($variant),+ }

        impl $name {
            pub const ALL: [$name; [$($name::$variant),+].len()] = [$($name::$variant),+];

            pub fn as_str(self) -> &'static str {
                match self { $($name::$variant => $text),+ }
            }
        }

        impl std::str::FromStr for $name {
            type Err = BookError;

            fn from_str(text: &str) -> Result<Self, BookError> {
                match text {
                    $($text => Ok($name::$variant),)+
                    _ => Err(BookError($error)),
                }
            }
        }
    };
}
pub(crate) use named_enum;

named_enum!(
    /// One of the book's three capital pools.
    SleeveId, "sleeve_unknown" {
        Options => "options",
        CashIntraday => "cash_intraday",
        CashSwing => "cash_swing",
    }
);

impl SleeveId {
    pub fn segment(self) -> Segment {
        match self {
            Self::Options => Segment::NseFo,
            Self::CashIntraday | Self::CashSwing => Segment::NseEq,
        }
    }

    /// The product a new entry in this sleeve opens.
    pub fn entry_product(self) -> Product {
        match self {
            Self::Options => Product::Nrml,
            Self::CashIntraday => Product::Mis,
            Self::CashSwing => Product::Cnc,
        }
    }

    /// Whether a lot of `product` may live in this sleeve. Cash intraday may
    /// hold CNC only after an MIS lot converts at the square-off.
    pub fn holds(self, product: Product) -> bool {
        matches!(
            (self, product),
            (Self::Options, Product::Nrml)
                | (Self::CashIntraday, Product::Mis | Product::Cnc)
                | (Self::CashSwing, Product::Cnc)
        )
    }

    /// A swing sleeve holds across sessions by design, so one bad day must
    /// not stop it from buying; only a drawdown or operator latch does.
    pub fn allows_daily_loss_latch(self) -> bool {
        !matches!(self, Self::CashSwing)
    }
}

named_enum!(
    /// The broker product a lot is held under.
    Product, "product_unknown" {
        Mis => "mis",
        Cnc => "cnc",
        Nrml => "nrml",
    }
);

impl Product {
    /// An MIS purchase is squared off the same session, so its turnover is
    /// intraday for STT.
    pub fn is_intraday_buy(self) -> bool {
        matches!(self, Self::Mis)
    }

    /// How a round trip of this product settles: MIS inside the session,
    /// everything else by delivery.
    pub fn settlement(self) -> crate::finance::Settlement {
        if self.is_intraday_buy() {
            crate::finance::Settlement::Intraday
        } else {
            crate::finance::Settlement::Delivery
        }
    }
}

named_enum!(
    /// Why a lot was sold.
    ExitReason, "exit_reason_unknown" {
        Stop => "stop",
        Target => "target",
        SlotEnd => "slot_end",
        MisSquareOff => "mis_square_off",
        SwingExit => "swing_exit",
        StrategyExit => "strategy_exit",
        ConversionUnwind => "conversion_unwind",
        ExpirySettle => "expiry_settle",
        Operator => "operator",
    }
);

/// When credited cash may leave the account. Sale proceeds can fund new
/// purchases at once but settle on the exchange's next settlement date,
/// which the caller supplies from the calendar; the book never derives one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "availability", rename_all = "snake_case")]
pub enum Availability {
    Settled,
    BuyOnly { settles_on: chrono::NaiveDate },
}

impl Availability {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Settled => "settled",
            Self::BuyOnly { .. } => "buy_only",
        }
    }

    pub fn settles_on(self) -> Option<chrono::NaiveDate> {
        match self {
            Self::Settled => None,
            Self::BuyOnly { settles_on } => Some(settles_on),
        }
    }

    /// The inverse of `(as_str, settles_on)`, as the store keeps it.
    pub fn from_parts(name: &str, settles_on: Option<chrono::NaiveDate>) -> BookResult<Self> {
        match (name, settles_on) {
            ("settled", None) => Ok(Self::Settled),
            ("buy_only", Some(settles_on)) => Ok(Self::BuyOnly { settles_on }),
            _ => Err(BookError("availability_invalid")),
        }
    }
}
