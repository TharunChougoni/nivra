use crate::runtime::wide::strategy_run::StrategyHealth;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct HealthTriggers {
    pub min_calls: u32,
    pub failure_rate_pct: u32,
}

impl Default for HealthTriggers {
    fn default() -> Self {
        Self {
            min_calls: 5,
            failure_rate_pct: 50,
        }
    }
}

impl HealthTriggers {
    pub(super) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub(super) fn validate(&self) -> bool {
        (1..=StrategyHealth::CALL_WINDOW as u32).contains(&self.min_calls)
            && (1..=100).contains(&self.failure_rate_pct)
    }
}
