//! The planner's `autoresearch` block: whether the loop runs, its campaign,
//! its IST-day ceilings and its per-turn reservation.
use crate::runtime::Result;
use crate::runtime::agent::ModelSpec;
use nivra_core::autoresearch::{DayLimits, slug_ok, usd_micros};
use nivra_store::market_archive::{BarUnit, ReleaseRef};
use serde::{Deserialize, Serialize};

/// The longest campaign window, in calendar months.
pub(crate) const MAX_DEVELOPMENT_MONTHS: u32 = 240;
/// The fewest scored months: the selection window is cut into three folds.
pub(crate) const MIN_SELECTION_MONTHS: u32 = 3;

/// The longest delay after a close the loop accepts.
pub(crate) const MAX_DELAY_AFTER_CLOSE_MINUTES: u32 = 8 * 60 + 30;

/// How paper-mode autoresearch chooses its finalist confirmation window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PaperHoldoutMode {
    /// Strict default: reserve two future calendar months after the freeze month.
    #[default]
    FutureMonths,
    /// Paper dev fast-path: confirm immediately on the campaign's already-reserved
    /// `selection_months` out-of-sample window so winners can translate to
    /// `quote_replay` and enter shadow without a two-month calendar wait.
    SelectionWindow,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct AutoresearchSettings {
    pub enabled: bool,
    pub campaign: CampaignSettings,
    pub day: DaySettings,
    pub turn: TurnSettings,
    /// IST minute on a trading day after which the loop waits for the seal.
    pub stop_minute: u32,
    /// Minutes after a session's own close before the loop's first step, so the
    /// overnight data and the day's books settle. Zero makes it step at the
    /// close.
    pub delay_after_close_minutes: u32,
    /// The keep rule's drawdown limit; absent uses the strategy acceptance limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_drawdown_bps: Option<i64>,
    /// Consecutive infrastructure failures that end the batch.
    pub max_consecutive_failures: u32,
    /// Attempts of one frozen experiment before it is abandoned.
    pub max_attempts: u32,
    /// Scored non-improvements that end a family branch.
    pub family_stall: u32,
    /// How long the controller waits before it asks the loop again while
    /// the loop waits for tape, a budget or a window.
    pub idle_poll_ms: i64,
    /// Review learned skill drafts with a review-lane turn.
    pub skill_review: bool,
    /// What every research turn works toward. Each turn hill-climbs with
    /// inline backtests until the target number of kept incumbents is reached
    /// or the trial allowance, the day's budget or the window ends.
    pub goal: GoalSettings,
    /// Forward shadow sessions a paper candidate needs (phase 4).
    pub forward_sessions_paper: u32,
    /// Forward shadow sessions a live candidate would need. Live is out of scope.
    pub forward_sessions_live: u32,
    /// Paper-only holdout confirmation window policy.
    pub paper_holdout: PaperHoldoutMode,
    /// The night's plan step. Absent runs no plan step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<PlanSettings>,
}

/// One `plan` turn per research night, before its first goal turn, on the
/// research lane with its own model. It has the same `turn` allowance and
/// timeout as a goal turn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PlanSettings {
    pub model: ModelSpec,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct CampaignSettings {
    /// A new name starts a new campaign with fresh frozen bounds.
    pub name: String,
    pub unit: BarUnit,
    /// Complete calendar months the campaign window spans, ending with the
    /// last complete month before it starts.
    pub development_months: u32,
    /// The window's last months, scored as three folds. The months before
    /// them are training.
    pub selection_months: u32,
    /// Read daily bars from this research history release instead of the live
    /// archive. Without `manifest_sha256` the campaign freezes the release the
    /// dataset has active when it starts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub research_history: Option<ReleaseRef>,
    /// Previous exchange sessions of outcomes embargoed before each scored fold.
    pub embargo_sessions: u32,
    /// NSE_EQ keys; absent uses the archived cash universe.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instruments: Option<Vec<String>>,
    /// Scored variants the campaign may spend. Every trial is counted.
    pub trial_cap: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct DaySettings {
    pub variants: u32,
    pub turns: u32,
    pub calls: u64,
    pub usd: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct TurnSettings {
    /// Worst-case billed calls reserved before a turn starts.
    pub calls: u64,
    /// Worst-case cost reserved before a turn starts.
    pub usd: f64,
    pub max_tool_calls: usize,
    pub timeout_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct GoalSettings {
    /// Plain-language research objective the agent works toward continuously.
    pub objective: String,
    /// Number of kept incumbents in the campaign that completes the goal.
    /// `0`, the default, runs without an early `goal_achieved` stop until
    /// `trial_cap`, the daily budget or the overnight window ends.
    pub target_incumbents: u32,
    /// Goal turns in a row without a backtest that end the night with
    /// `ideas_exhausted`: the research lane has nothing left to test.
    pub max_idle_turns: u32,
}

impl Default for GoalSettings {
    fn default() -> Self {
        Self {
            objective: "Find kept strategies that beat cash after modeled costs across the frozen folds within drawdown limits, then hill-climb the strongest incumbent(s).".into(),
            target_incumbents: 0,
            max_idle_turns: 2,
        }
    }
}

impl Default for AutoresearchSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            campaign: CampaignSettings::default(),
            day: DaySettings::default(),
            turn: TurnSettings::default(),
            stop_minute: 8 * 60 + 30,
            delay_after_close_minutes: 5 * 60,
            max_drawdown_bps: None,
            max_consecutive_failures: 2,
            max_attempts: 3,
            family_stall: 3,
            idle_poll_ms: 300_000,
            skill_review: true,
            goal: GoalSettings::default(),
            forward_sessions_paper: 1,
            forward_sessions_live: 10,
            paper_holdout: PaperHoldoutMode::FutureMonths,
            plan: None,
        }
    }
}

impl Default for CampaignSettings {
    fn default() -> Self {
        Self {
            name: "bars-v2".into(),
            unit: BarUnit::Day,
            development_months: 11,
            selection_months: 3,
            research_history: None,
            embargo_sessions: 1,
            instruments: None,
            trial_cap: 60,
        }
    }
}

impl Default for DaySettings {
    fn default() -> Self {
        Self {
            variants: 30,
            turns: 60,
            calls: 200,
            usd: 8.0,
        }
    }
}

impl Default for TurnSettings {
    fn default() -> Self {
        Self {
            calls: 8,
            usd: 0.4,
            max_tool_calls: 8,
            timeout_ms: 120_000,
        }
    }
}

impl AutoresearchSettings {
    pub(crate) fn validate(&self) -> Result<()> {
        let c = &self.campaign;
        let ok = slug_ok(&c.name, 48)
            && (MIN_SELECTION_MONTHS..c.development_months).contains(&c.selection_months)
            && c.development_months <= MAX_DEVELOPMENT_MONTHS
            && c.research_history.as_ref().is_none_or(|release| {
                release.validate() && c.unit == BarUnit::Day
            })
            && c.embargo_sessions <= 20
            && (1..=10_000).contains(&c.trial_cap)
            && c.instruments.as_ref().is_none_or(|keys| {
                !keys.is_empty()
                    && keys.len() <= 500
                    && keys.iter().all(|k| k.starts_with("NSE_EQ|"))
            })
            && (1..=1_000).contains(&self.day.variants)
            && (1..=1_000).contains(&self.day.turns)
            && (1..=100_000).contains(&self.day.calls)
            && self.day.usd.is_finite()
            && self.day.usd > 0.0
            && self.day.usd <= 1_000.0
            && (1..=10_000).contains(&self.turn.calls)
            && self.turn.usd.is_finite()
            && self.turn.usd > 0.0
            && self.turn.usd <= self.day.usd
            && (1..=2_000).contains(&self.turn.max_tool_calls)
            && (10_000..=18_000_000).contains(&self.turn.timeout_ms)
            && !self.goal.objective.trim().is_empty()
            && self.goal.objective.len() <= 2_000
            && self.goal.target_incumbents <= 100
            && (1..=10).contains(&self.goal.max_idle_turns)
            && self.stop_minute < 24 * 60
            // A longer delay would open the night after midnight, in the part of
            // the schedule the next session owns.
            && self.delay_after_close_minutes <= MAX_DELAY_AFTER_CLOSE_MINUTES
            && self
                .max_drawdown_bps
                .is_none_or(|bps| (1..=10_000).contains(&bps))
            && (1..=10).contains(&self.max_consecutive_failures)
            && (1..=10).contains(&self.max_attempts)
            && (1..=20).contains(&self.family_stall)
            && (10_000..=3_600_000).contains(&self.idle_poll_ms)
            && (1..=60).contains(&self.forward_sessions_paper)
            && (1..=60).contains(&self.forward_sessions_live)
            && self
                .plan
                .as_ref()
                .is_none_or(|plan| plan.model.valid());
        if ok {
            Ok(())
        } else {
            Err("autoresearch_settings_invalid".into())
        }
    }

    pub(crate) fn day_limits(&self) -> DayLimits {
        DayLimits {
            variants: self.day.variants,
            turns: self.day.turns,
            calls: self.day.calls,
            usd_micros: usd_micros(self.day.usd),
        }
    }
}
