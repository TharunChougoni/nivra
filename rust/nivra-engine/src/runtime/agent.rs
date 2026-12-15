//! The pi agent service. pi owns every model call (providers, sessions,
//! compaction, cost); Rust decides when a lane turn runs, serves its tools,
//! validates its plan and enforces its budgets. Default off: without a
//! `planner.agent` block no agent process starts.
use super::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

mod breaker;
mod brief;
pub mod check;
mod client;
pub(crate) mod jobs;
pub(crate) mod lanes;
pub(crate) mod mailbox;
pub(crate) mod playbooks;
pub(crate) mod protocol;
mod requests;
pub(crate) mod service;
pub(crate) mod tools;
pub(crate) mod triggers;
pub mod turn_cli;

pub(crate) use brief::RegimeFacts;
pub use client::command;
pub(crate) use client::{Agent, AgentClient};
pub(crate) use lanes::{JournaledTurn, latest_turns, read_spend};
pub(crate) use tools::REASON_SCHEMA_CHARS;
pub(crate) use triggers::{Ranked, TriggerSettings};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lane {
    /// Cash strategy supervision: the pre-open choice, the open and pre-close
    /// reviews, regime changes, strategy health and quiet sessions. Ends each
    /// turn with a `strategy_select`.
    Desk,
    Research,
    Review,
}

impl Lane {
    pub const fn as_str(self) -> &'static str {
        match self {
            Lane::Desk => "desk",
            Lane::Research => "research",
            Lane::Review => "review",
        }
    }

    /// The canonical role (`portfolio`, `researcher` or `reviewer`) journalled
    /// beside the lane name.
    pub(crate) const fn role(self) -> &'static str {
        match self {
            Lane::Desk => "portfolio",
            Lane::Research => "researcher",
            Lane::Review => "reviewer",
        }
    }
}

/// The provider and model pi uses for a lane. Switching models is a config
/// change only; the agent resolves any provider pi knows or `models.json` adds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelSpec {
    pub provider: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
}

impl ModelSpec {
    /// The agent refuses any other thinking level as a protocol error, which
    /// would leave the turn waiting for its deadline.
    pub(crate) fn valid(&self) -> bool {
        !self.provider.is_empty()
            && !self.id.is_empty()
            && self.thinking.as_deref().is_none_or(|level| {
                matches!(
                    level,
                    "off" | "minimal" | "low" | "medium" | "high" | "xhigh"
                )
            })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneSettings {
    pub model: ModelSpec,
    /// Runs the turn instead when the primary fails before any output with a
    /// usage limit, an auth failure or a provider rejection; never after a
    /// tool ran. Each switch is journalled with its reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<ModelSpec>,
    /// Model requests per session date, counted from pi's usage reports.
    pub daily_calls: u64,
    /// Spend per session date in US dollars, from pi's cost reports.
    pub daily_cost_usd: f64,
    #[serde(default = "default_turn_timeout_ms")]
    pub turn_timeout_ms: u64,
    #[serde(default = "default_max_tool_calls")]
    pub max_tool_calls: usize,
    /// Context size in tokens at which pi compacts the lane session. Without
    /// it pi compacts only 16k tokens short of the model's window, which on a
    /// long-context model keeps every call paying for a near-full context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_at_tokens: Option<u64>,
}

fn default_turn_timeout_ms() -> u64 {
    180_000
}
fn default_max_tool_calls() -> usize {
    40
}

/// What the lanes' choices may change.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AgentMode {
    /// Turns are journalled and change no paper book.
    #[default]
    Shadow,
    /// The lanes serve the paper book the controller trades.
    Paper,
}

impl AgentMode {
    fn is_shadow(&self) -> bool {
        *self == Self::Shadow
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSettings {
    /// Node 22.19+ executable.
    pub node: PathBuf,
    /// The built agent entry, `agent/dist/src/main.js`.
    pub entry: PathBuf,
    /// The application's own pi directory: `auth.json` and `models.json`.
    /// Rust never reads it; only the agent process does.
    pub agent_dir: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompts: Option<PathBuf>,
    pub lanes: BTreeMap<Lane, LaneSettings>,
    #[serde(default, skip_serializing_if = "AgentMode::is_shadow")]
    pub(crate) mode: AgentMode,
    /// Environment variable names passed to the agent, such as a key that
    /// `models.json` reads. Nothing else is inherited besides `PATH`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pass_env: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) triggers: Option<TriggerSettings>,
    /// How long the background worker's pi process (research, review and the
    /// research loop) may sit idle before it is stopped. The desk's process
    /// runs for the whole session.
    #[serde(
        default = "default_background_idle_ms",
        skip_serializing_if = "is_default_background_idle_ms"
    )]
    pub background_idle_ms: u64,
}

fn default_background_idle_ms() -> u64 {
    600_000
}
fn is_default_background_idle_ms(value: &u64) -> bool {
    *value == default_background_idle_ms()
}

impl AgentSettings {
    /// Directory holding editable lane and task prompts (`prompts`, else `<agent package>/prompts`).
    pub fn prompts_dir(&self) -> Option<PathBuf> {
        if let Some(dir) = &self.prompts {
            return Some(dir.clone());
        }
        self.entry
            .ancestors()
            .find(|dir| dir.join("package.json").is_file())
            .map(|package| package.join("prompts"))
    }

    pub(crate) fn validate(&self) -> Result<()> {
        let ok = self.node.is_absolute()
            && self.entry.is_absolute()
            && self.agent_dir.is_absolute()
            && self.prompts.as_ref().is_none_or(|p| p.is_absolute())
            && !self.lanes.is_empty()
            && self.lanes.values().all(|lane| {
                lane.model.valid()
                    && lane.fallback.as_ref().is_none_or(|fallback| {
                        fallback.valid()
                            && (&fallback.provider, &fallback.id)
                                != (&lane.model.provider, &lane.model.id)
                    })
                    && lane.daily_calls > 0
                    && lane.daily_cost_usd.is_finite()
                    && lane.daily_cost_usd > 0.0
                    && (1_000..=18_000_000).contains(&lane.turn_timeout_ms)
                    && (1..=2_000).contains(&lane.max_tool_calls)
                    && lane
                        .compact_at_tokens
                        .is_none_or(|tokens| (32_000..=2_000_000).contains(&tokens))
            })
            && self.pass_env.len() <= 16
            && self.pass_env.iter().all(|name| {
                (1..=64).contains(&name.len())
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                    && !matches!(name.as_str(), "PATH" | "HOME")
            })
            && self.triggers.as_ref().is_none_or(TriggerSettings::validate)
            && (10_000..=86_400_000).contains(&self.background_idle_ms);
        if ok {
            Ok(())
        } else {
            Err("agent_settings_invalid".into())
        }
    }
    /// The shipped skills beside the agent entry: `agent/skills` for
    /// `agent/dist/src/main.js`, as the agent itself loads them.
    pub(crate) fn skills_root(&self) -> Option<PathBuf> {
        Some(self.entry.ancestors().nth(3)?.join("skills"))
    }
    pub(crate) fn triggers(&self) -> TriggerSettings {
        self.triggers.clone().unwrap_or_default()
    }
    pub(crate) fn lane(&self, lane: Lane) -> Result<&LaneSettings> {
        self.lanes
            .get(&lane)
            .ok_or_else(|| "agent_lane_not_configured".into())
    }
}
