//! The swing sleeve's standing plans: one CNC entry with its stop and target,
//! carried across sessions until it fills out, is cancelled or expires.

use super::{BookError, BookResult, named_enum};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

/// One planned swing trade, prices in paise.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwingPlan {
    pub plan_id: String,
    pub symbol: String,
    pub units: u64,
    pub entry_paise: i64,
    pub stop_paise: i64,
    pub target_paise: i64,
    /// The last session the entry may fill.
    pub valid_until: NaiveDate,
}

impl SwingPlan {
    pub fn validate(&self) -> BookResult<()> {
        if self.plan_id.is_empty() || self.symbol.is_empty() || self.units == 0 {
            return Err(BookError("swing_plan_invalid"));
        }
        if !(0 < self.stop_paise
            && self.stop_paise < self.entry_paise
            && self.entry_paise < self.target_paise)
        {
            return Err(BookError("swing_plan_prices_invalid"));
        }
        Ok(())
    }
}

named_enum!(
    /// Where a plan's orders stand.
    SwingOrderState, "swing_order_state_unknown" {
        Pending => "pending",
        Entered => "entered",
        Exited => "exited",
        Cancelled => "cancelled",
        Expired => "expired",
    }
);

impl SwingOrderState {
    /// A plan moves forward only: pending to entered or a terminal state,
    /// entered to exited.
    pub fn can_move_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (
                Self::Pending,
                Self::Entered | Self::Cancelled | Self::Expired
            ) | (Self::Entered, Self::Exited)
        )
    }
}

/// A plan and its state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwingOrder {
    pub plan: SwingPlan,
    pub state: SwingOrderState,
    pub updated_ms: i64,
}
