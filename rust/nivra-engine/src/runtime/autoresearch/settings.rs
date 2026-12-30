//! The planner's `autoresearch` block: whether the five-arena loop runs, each
//! arena's data split and budgets, the gates, the forward test, the night's
//! IST ceilings and its per-turn reservation.
use crate::runtime::Result;
use crate::runtime::agent::ModelSpec;
use chrono::NaiveDate;
use nivra_core::autoresearch::{DayLimits, usd_micros};
use nivra_core::research::{ArenaId, ForwardPolicy, Gates, InstrumentSplit, PinnedRelease};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The longest delay after a close the loop accepts.
pub(crate) const MAX_DELAY_AFTER_CLOSE_MINUTES: u32 = 8 * 60 + 30;
/// The pinned release an options partition validates against as a historical
/// challenge beside its recent block.
pub(crate) const OPTIONS_CHALLENGE_RELEASE: &str = "nifty_options_minute_2017";
/// The options release explore and the recent validate block read.
pub(crate) const OPTIONS_PRIMARY_RELEASE: &str = "nifty_options_minute";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct AutoresearchSettings {
    pub enabled: bool,
    /// Every arena, keyed `cash_swing`, `cash_intraday`, `options:open`,
    /// `options:midday` and `options:afternoon`. A missing key keeps its
    /// default, and a key that is present overrides only the fields it names
    /// on top of that arena's own defaults.
    #[serde(deserialize_with = "arenas")]
    pub arenas: BTreeMap<ArenaId, ArenaSettings>,
    /// The explore and validate gates. `require_flat` is decided per arena:
    /// only cash swing may hold positions at the end of a run.
    pub gates: Gates,
    pub forward: ForwardSettings,
    /// IST minute that ends the research night.
    pub stop_minute: u32,
    /// Minutes after a session's own close before the loop's first step.
    pub delay_after_close_minutes: u32,
    pub day: DaySettings,
    pub turn: TurnSettings,
    /// Optional adviser for one Markdown brief at the start of the night.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<PlanSettings>,
    /// Review learned skill drafts with a review-lane turn.
    pub skill_review: bool,
    /// How long the controller waits before it asks the loop again while
    /// the loop waits for data, a budget or a window.
    pub idle_poll_ms: i64,
    /// Consecutive failed turns that end the night's work.
    pub max_consecutive_failures: u32,
}

/// One arena's data, split and budgets.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ArenaSettings {
    pub enabled: bool,
    /// Pinned research-history releases this arena reads. Options validation
    /// needs `nifty_options_minute_2017` pinned by its manifest.
    pub release_refs: Vec<PinnedRelease>,
    /// The first day explore may read.
    pub history_from: NaiveDate,
    /// The newest calendar months held out as the validate block.
    pub validate_months: u32,
    /// Validation looks a partition allows before it rolls.
    pub look_budget: u32,
    /// Optional cap on validation looks spent in one research night (rolling
    /// 18-hour window) so an arena cannot exhaust its entire partition budget
    /// in a single night.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_looks_per_night: Option<u32>,
    /// Months of new sealed data that roll a partition.
    pub roll_months: u32,
    /// Versions this arena may forward-test at once.
    pub forward_capacity: u32,
    /// The host's per-side spread in bps; the stress run doubles it.
    pub spread_bps: u32,
    /// The deterministic 70/30 instrument split for cash arenas.
    pub instrument_split: Option<InstrumentSplit>,
    /// Most liquid instruments a cash intraday run trades.
    pub universe_size: usize,
    /// The frozen decision latency of intraday replays.
    pub decision_latency_ms: u64,
    /// Optional per-arena max drawdown ceiling in bps (overrides `gates.max_drawdown_bps`
    /// and caps the arena's forward drawdown ceiling).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_drawdown_bps: Option<i64>,
    /// Optional per-arena maximum parameter count (overrides `gates.max_params`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_params: Option<u32>,
    /// Optional per-arena minimum annualized trade rate (overrides `gates.min_trades_per_year`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_trades_per_year: Option<f64>,
    /// Optional per-arena maximum consecutive zero-P&L sessions (overrides `gates.max_zero_trade_streak`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_zero_trade_streak: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ForwardSettings {
    pub swing_sessions: u32,
    pub intraday_sessions: u32,
    /// Sessions per options slot.
    pub options_sessions: u32,
    pub min_check_sessions: u32,
    pub min_trades: u64,
    pub max_drawdown_bps: i64,
    /// The Pocock boundary's overall false-reject rate.
    pub reject_alpha: f64,
    /// A forward session's drawdown above this multiple of the validate
    /// drawdown demotes, never above `max_drawdown_bps`.
    pub drawdown_multiple: f64,
    /// When an arena has no eligible version, its forward versions are
    /// offered on the desk menu labelled `probation`.
    pub probation_when_empty: bool,
}

fn default_true() -> bool {
    true
}

/// One `plan` turn per research night, on the research lane
/// with its own model and the same turn allowance as a goal turn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PlanSettings {
    /// Run the nightly adviser plan turn. Defaults to `true` when the `plan`
    /// block is present; set `false` to run researcher-only search and
    /// hillclimbing while keeping the saved `model` config.
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelSpec>,
}

impl PlanSettings {
    pub(crate) fn valid(&self) -> bool {
        match (&self.model, self.enabled) {
            (Some(model), _) => model.valid(),
            (None, false) => true,
            (None, true) => false,
        }
    }

    pub(crate) fn active_model(&self) -> Option<&ModelSpec> {
        self.enabled.then_some(self.model.as_ref()).flatten()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct DaySettings {
    /// Explore evaluations the night may spend across all arenas; the
    /// allocator splits them into per-arena quotas.
    pub variants: u32,
    pub turns: u32,
    pub calls: u64,
    pub usd: f64,
    /// Evaluator compute the allocator splits across arenas.
    pub compute_minutes: u32,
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

/// Each arena starts from its own defaults; the config overrides fields.
fn arenas<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<BTreeMap<ArenaId, ArenaSettings>, D::Error> {
    use serde::de::Error;
    let given: BTreeMap<ArenaId, serde_json::Value> = BTreeMap::deserialize(d)?;
    ArenaId::ALL
        .into_iter()
        .map(|arena| {
            let mut value = serde_json::to_value(ArenaSettings::default_for(arena))
                .map_err(D::Error::custom)?;
            if let Some(overrides) = given.get(&arena) {
                let fields = overrides
                    .as_object()
                    .ok_or_else(|| D::Error::custom("arena_settings_invalid"))?;
                for (key, field) in fields {
                    value[key] = field.clone();
                }
            }
            Ok((
                arena,
                serde_json::from_value(value).map_err(D::Error::custom)?,
            ))
        })
        .collect()
}

fn date(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).expect("valid date")
}

impl ArenaSettings {
    pub(crate) fn default_for(arena: ArenaId) -> Self {
        let cash = arena.slot().is_none();
        Self {
            enabled: true,
            release_refs: Vec::new(),
            history_from: match arena {
                ArenaId::CashSwing => date(2016, 1, 1),
                ArenaId::CashIntraday => date(2026, 1, 2),
                _ => date(2021, 5, 24),
            },
            validate_months: if arena == ArenaId::CashIntraday { 2 } else { 6 },
            look_budget: 4,
            max_looks_per_night: None,
            roll_months: 3,
            forward_capacity: 6,
            // Recorded top-50 NSE cash quotes show a ~2.2 bps full spread
            // (~1.1 bps per side); options stay at their wider 10 bps per
            // side host assumption.
            spread_bps: match arena {
                ArenaId::CashIntraday => 1,
                _ => 10,
            },
            instrument_split: cash.then(InstrumentSplit::default),
            universe_size: 50,
            decision_latency_ms: 50,
            max_drawdown_bps: None,
            max_params: None,
            min_trades_per_year: None,
            max_zero_trade_streak: None,
        }
    }

    fn valid(&self, arena: ArenaId) -> bool {
        (1..=60).contains(&self.validate_months)
            && (1..=200).contains(&self.look_budget)
            && self
                .max_looks_per_night
                .is_none_or(|n| (1..=self.look_budget).contains(&n))
            && (1..=24).contains(&self.roll_months)
            && (1..=20).contains(&self.forward_capacity)
            && (1..=500).contains(&self.spread_bps)
            && (1..=500).contains(&self.universe_size)
            && self.decision_latency_ms <= 10_000
            && self
                .max_drawdown_bps
                .is_none_or(|bps| (1..=10_000).contains(&bps))
            && self.max_params.is_none_or(|n| (1..=200).contains(&n))
            && self
                .min_trades_per_year
                .is_none_or(|r| r.is_finite() && r > 0.0 && r <= 5000.0)
            && self
                .max_zero_trade_streak
                .is_none_or(|n| (1..=1000).contains(&n))
            && self
                .instrument_split
                .as_ref()
                .is_none_or(|s| (1..10).contains(&s.explore_mod) && !s.salt.is_empty())
            && (arena.slot().is_none() || self.instrument_split.is_none())
            && self
                .release_refs
                .iter()
                .all(|r| !r.name.is_empty() && nivra_core::hash::is_sha256_hex(&r.manifest_sha256))
    }

    /// The pinned historical options challenge, when configured.
    pub(crate) fn challenge(&self) -> Option<&PinnedRelease> {
        self.release_refs
            .iter()
            .find(|r| r.name == OPTIONS_CHALLENGE_RELEASE)
    }
}

impl Default for ArenaSettings {
    fn default() -> Self {
        Self::default_for(ArenaId::CashSwing)
    }
}

impl Default for ForwardSettings {
    fn default() -> Self {
        let policy = ForwardPolicy::default();
        Self {
            swing_sessions: 20,
            intraday_sessions: 20,
            options_sessions: 30,
            min_check_sessions: policy.min_check_sessions as u32,
            min_trades: policy.min_trades,
            max_drawdown_bps: policy.max_drawdown_bps,
            reject_alpha: policy.reject_alpha,
            drawdown_multiple: 2.0,
            probation_when_empty: true,
        }
    }
}

impl ForwardSettings {
    /// The arena's forward policy. `validate_drawdown_bps` tightens the
    /// drawdown limit to the configured multiple of what validation saw.
    pub(crate) fn policy(
        &self,
        arena: ArenaId,
        validate_drawdown_bps: Option<i64>,
    ) -> ForwardPolicy {
        let sessions = match arena {
            ArenaId::CashSwing => self.swing_sessions,
            ArenaId::CashIntraday => self.intraday_sessions,
            _ => self.options_sessions,
        };
        let multiple = validate_drawdown_bps
            .map(|bps| (bps.max(50) as f64 * self.drawdown_multiple).ceil() as i64);
        ForwardPolicy {
            min_sessions: sessions as usize,
            min_check_sessions: self.min_check_sessions as usize,
            min_trades: self.min_trades,
            max_drawdown_bps: multiple
                .map_or(self.max_drawdown_bps, |m| m.min(self.max_drawdown_bps)),
            reject_alpha: self.reject_alpha,
        }
    }
}

impl Default for AutoresearchSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            arenas: ArenaId::ALL
                .into_iter()
                .map(|arena| (arena, ArenaSettings::default_for(arena)))
                .collect(),
            gates: Gates::default(),
            forward: ForwardSettings::default(),
            stop_minute: 8 * 60 + 30,
            delay_after_close_minutes: 5 * 60,
            day: DaySettings::default(),
            turn: TurnSettings::default(),
            plan: None,
            skill_review: true,
            idle_poll_ms: 300_000,
            max_consecutive_failures: 2,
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
            compute_minutes: 360,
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
        let forward = &self.forward;
        let ok = self.gates.validate().is_ok()
            && self.arenas.iter().all(|(arena, s)| s.valid(*arena))
            && [
                forward.swing_sessions,
                forward.intraday_sessions,
                forward.options_sessions,
            ]
            .iter()
            .all(|n| (forward.min_check_sessions.max(1)..=250).contains(n))
            && forward.min_check_sessions >= 1
            && forward.min_trades >= 1
            && (1..=10_000).contains(&forward.max_drawdown_bps)
            && forward.reject_alpha > 0.0
            && forward.reject_alpha < 0.5
            && forward.drawdown_multiple.is_finite()
            && (1.0..=20.0).contains(&forward.drawdown_multiple)
            && (1..=1_000).contains(&self.day.variants)
            && (1..=1_000).contains(&self.day.turns)
            && (1..=100_000).contains(&self.day.calls)
            && (1..=1_440).contains(&self.day.compute_minutes)
            && self.day.usd.is_finite()
            && self.day.usd > 0.0
            && self.day.usd <= 1_000.0
            && (1..=10_000).contains(&self.turn.calls)
            && self.turn.usd.is_finite()
            && self.turn.usd > 0.0
            && self.turn.usd <= self.day.usd
            && (1..=2_000).contains(&self.turn.max_tool_calls)
            && (10_000..=18_000_000).contains(&self.turn.timeout_ms)
            && self.stop_minute < 24 * 60
            // A longer delay would open the night after midnight, in the part of
            // the schedule the next session owns.
            && self.delay_after_close_minutes <= MAX_DELAY_AFTER_CLOSE_MINUTES
            && (1..=10).contains(&self.max_consecutive_failures)
            && (10_000..=3_600_000).contains(&self.idle_poll_ms)
            && self.plan.as_ref().is_none_or(PlanSettings::valid);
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

    /// The night plan step's model when the plan step is configured and enabled.
    pub(crate) fn plan_model(&self) -> Option<&ModelSpec> {
        self.plan.as_ref().and_then(PlanSettings::active_model)
    }

    /// The arena's settings; a missing key keeps the arena's defaults.
    pub(crate) fn arena(&self, arena: ArenaId) -> ArenaSettings {
        self.arenas
            .get(&arena)
            .cloned()
            .unwrap_or_else(|| ArenaSettings::default_for(arena))
    }

    /// The gates for one arena: only cash swing may end holding positions, and
    /// an arena may override global drawdown, parsimony, and activity limits.
    pub(crate) fn gates_for(&self, arena: ArenaId) -> Gates {
        let mut gates = Gates {
            require_flat: arena != ArenaId::CashSwing,
            ..self.gates.clone()
        };
        let s = self.arena(arena);
        if let Some(bps) = s.max_drawdown_bps {
            gates.max_drawdown_bps = bps;
        }
        if let Some(max_params) = s.max_params {
            gates.max_params = Some(max_params);
        }
        if let Some(min_rate) = s.min_trades_per_year {
            gates.min_trades_per_year = Some(min_rate);
        }
        if let Some(max_streak) = s.max_zero_trade_streak {
            gates.max_zero_trade_streak = Some(max_streak);
        }
        gates
    }

    /// The arena's forward policy, honoring an arena-specific drawdown ceiling
    /// when configured.
    pub(crate) fn forward_policy(
        &self,
        arena: ArenaId,
        validate_drawdown_bps: Option<i64>,
    ) -> ForwardPolicy {
        let mut forward = self.forward.clone();
        if let Some(bps) = self.arena(arena).max_drawdown_bps {
            forward.max_drawdown_bps = forward.max_drawdown_bps.max(bps);
        }
        forward.policy(arena, validate_drawdown_bps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cash_intraday_default_spread_matches_measured_cash_spread() {
        assert_eq!(
            ArenaSettings::default_for(ArenaId::CashIntraday).spread_bps,
            1
        );
        assert_eq!(
            ArenaSettings::default_for(ArenaId::OptionsOpen).spread_bps,
            10
        );
        assert_eq!(
            ArenaSettings::default_for(ArenaId::OptionsMidday).spread_bps,
            10
        );
        assert_eq!(
            ArenaSettings::default_for(ArenaId::OptionsAfternoon).spread_bps,
            10
        );
        let mut cfg = AutoresearchSettings::default();
        cfg.gates.max_params = Some(16);
        cfg.gates.min_trades_per_year = Some(20.0);
        cfg.gates.max_zero_trade_streak = Some(60);
        let intraday = cfg.arenas.get_mut(&ArenaId::CashIntraday).unwrap();
        intraday.max_params = Some(12);
        intraday.min_trades_per_year = Some(40.0);
        intraday.max_zero_trade_streak = Some(25);
        assert!(intraday.valid(ArenaId::CashIntraday));
        let intraday_gates = cfg.gates_for(ArenaId::CashIntraday);
        assert_eq!(intraday_gates.max_params, Some(12));
        assert_eq!(intraday_gates.min_trades_per_year, Some(40.0));
        assert_eq!(intraday_gates.max_zero_trade_streak, Some(25));
        let swing_gates = cfg.gates_for(ArenaId::CashSwing);
        assert_eq!(swing_gates.max_params, Some(16));
        assert_eq!(swing_gates.min_trades_per_year, Some(20.0));
        assert_eq!(swing_gates.max_zero_trade_streak, Some(60));
        let intraday = cfg.arenas.get_mut(&ArenaId::CashIntraday).unwrap();
        intraday.max_params = Some(0);
        assert!(!intraday.valid(ArenaId::CashIntraday));
        intraday.max_params = Some(12);
        intraday.min_trades_per_year = Some(f64::NAN);
        assert!(!intraday.valid(ArenaId::CashIntraday));
        intraday.min_trades_per_year = Some(40.0);
        intraday.max_zero_trade_streak = Some(1001);
        assert!(!intraday.valid(ArenaId::CashIntraday));
    }
}
