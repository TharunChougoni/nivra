//! Deterministic triggers: Rust decides when a lane turn runs, the model
//! decides what to do. The lane coordinator feeds one observation per
//! controller snapshot; the engine fires each trigger once and the
//! coordinator journals it as a durable lane job.
use super::Lane;
use nivra_core::book::{SessionSlot, SlotPhase, SlotSchedule};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

mod health;
use crate::runtime::options::signal::SignalSettings;

use health::HealthTriggers;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TriggerSettings {
    #[serde(default)]
    pub desk: DeskTriggers,
    #[serde(default)]
    pub research: ResearchTriggers,
    #[serde(default)]
    pub review: ReviewTriggers,
    /// Option chain signals the host archives; they start no turn. Left out at
    /// its defaults so a sealed policy hash does not change.
    #[serde(default, skip_serializing_if = "SignalSettings::is_default")]
    pub fo: SignalSettings,
}

/// When the desk lane runs to supervise the cash strategy.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct DeskTriggers {
    /// Leading ranks the full-depth tape watches.
    pub top_k: usize,
    pub losing_steps_bps: Vec<u32>,
    /// Exchange-local minute of the pre-close turn.
    pub pre_close_minute: u32,
    /// Exchange-local minute of the pre-open strategy choice, once history
    /// is prepared. Fires only with strategy execution on.
    #[serde(
        default = "default_pre_open_minute",
        skip_serializing_if = "is_default_pre_open_minute"
    )]
    pub pre_open_minute: u32,
    #[serde(default, skip_serializing_if = "HealthTriggers::is_default")]
    pub strategy_health: HealthTriggers,
}

fn default_pre_open_minute() -> u32 {
    9 * 60
}
fn is_default_pre_open_minute(v: &u32) -> bool {
    *v == default_pre_open_minute()
}
impl Default for DeskTriggers {
    fn default() -> Self {
        Self {
            top_k: 5,
            losing_steps_bps: vec![100, 200],
            pre_close_minute: 15 * 60,
            pre_open_minute: default_pre_open_minute(),
            strategy_health: HealthTriggers::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ResearchTriggers {
    pub request_ttl_ms: i64,
    pub max_open_requests: usize,
}

impl Default for ResearchTriggers {
    fn default() -> Self {
        Self {
            request_ttl_ms: 2 * 3_600_000,
            max_open_requests: 4,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ReviewTriggers {
    pub seal: bool,
}

impl Default for ReviewTriggers {
    fn default() -> Self {
        Self { seal: true }
    }
}

impl TriggerSettings {
    pub(crate) fn validate(&self) -> bool {
        let e = &self.desk;
        let r = &self.research;
        (1..=20).contains(&e.top_k)
            && e.losing_steps_bps
                .iter()
                .all(|bps| (1..=10000).contains(bps))
            && e.losing_steps_bps.windows(2).all(|w| w[0] < w[1])
            && e.pre_close_minute < 24 * 60
            && e.pre_open_minute < 24 * 60
            && (60_000..=86_400_000).contains(&r.request_ttl_ms)
            && (1..=32).contains(&r.max_open_requests)
            && self.fo.validate()
            && e.strategy_health.validate()
    }
}

/// Every trigger, in priority order: a merged batch runs under its smallest
/// kind. Each kind's lane, goal and terminal call live in its
/// [playbook](super::playbooks).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TriggerKind {
    Schedule,
    /// The pre-open turn that chooses today's strategy.
    PreOpen,
    StrategyHealth,
    Request,
    /// The once-a-session research turn after the seal and the review.
    AfterClose,

    Agenda,
    /// No accepted strategy can run today: replay references over recent
    /// sessions and register what passes.
    StrategySearch,
    Seal,
}

impl TriggerKind {
    pub(crate) const fn lane(self) -> Lane {
        super::playbooks::playbook(self).lane
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Trigger {
    pub kind: TriggerKind,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instrument_key: Option<String>,
    pub score: Option<f64>,
    pub observed_ms: i64,
}

impl Trigger {
    pub(crate) fn new(kind: TriggerKind, reason: &str, observed_ms: i64) -> Self {
        Self {
            kind,
            reason: reason.to_owned(),
            instrument_key: None,
            score: None,
            observed_ms,
        }
    }
}

/// Where the session is. `Sealed` follows the close once the day is reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Phase {
    PreOpen,
    Open,
    PreClose,
    Closed,
    Sealed,
}

impl Phase {
    pub(crate) fn at(minute: u32, start: u32, pre_close: u32, end: u32, sealed: bool) -> Self {
        if sealed {
            Self::Sealed
        } else if minute < start {
            Self::PreOpen
        } else if minute >= end {
            Self::Closed
        } else if minute >= pre_close {
            Self::PreClose
        } else {
            Self::Open
        }
    }
    pub(crate) const fn trading(self) -> bool {
        matches!(self, Self::Open | Self::PreClose)
    }
}

/// One row of the live ranking, best first. Until promoted rankers exist this
/// is the built-in scanner ranking.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Ranked {
    pub instrument_key: String,
    pub score: f64,
}

/// One scan cycle as the engine sees it.
pub(crate) struct Observation<'a> {
    pub now: i64,
    pub minute: u32,
    pub phase: Phase,
    pub options: Option<SlotSchedule>,
    pub swing: bool,
    pub loss_bps: u64,
    pub research_budget_left: bool,
    pub requests_queued: usize,
    /// A research lane is configured and this session's after-close turn has
    /// not been claimed on disk.
    pub after_close_due: bool,
    /// A review turn is running; the after-close turn waits for it.
    pub review_running: bool,
    /// Kinds with a job still queued or running.
    pub open: &'a BTreeSet<TriggerKind>,
    pub strategy_supervision: bool,
    /// An accepted library version, not a fallback, is what runs.
    pub strategy_accepted: bool,
}

#[derive(Clone, Default)]
pub(crate) struct TriggerEngine {
    settings: TriggerSettings,
    slots: BTreeSet<SessionSlot>,
    losses: BTreeSet<u32>,
    pre_open: BTreeSet<String>,
    strategy_search: bool,

    sealed: bool,
    after_close: bool,
}

impl TriggerEngine {
    pub(crate) fn new(settings: TriggerSettings) -> Self {
        Self {
            settings,
            ..Self::default()
        }
    }

    pub(crate) fn settings(&self) -> &TriggerSettings {
        &self.settings
    }

    /// Evaluate one scan cycle. Returns the triggers that fired, in priority
    /// order.
    pub(crate) fn observe(&mut self, o: &Observation<'_>) -> Vec<Trigger> {
        let mut fired = Vec::new();
        if o.phase.trading() && o.strategy_supervision {
            if let Some(schedule) = o.options
                && let SlotPhase::Entry(slot) = schedule.at(o.minute)
                && o.minute < schedule.window(slot).entry_from + 15
                && self.slots.insert(slot)
            {
                fired.push(Trigger::new(TriggerKind::Schedule, slot.as_str(), o.now));
            }
            // One turn for the highest step crossed; the lower ones are spent.
            if let Some(step) = self
                .settings
                .desk
                .losing_steps_bps
                .iter()
                .rev()
                .find(|step| o.loss_bps >= u64::from(**step))
                .filter(|step| !self.losses.contains(step))
            {
                let mut trigger = Trigger::new(TriggerKind::StrategyHealth, "losing", o.now);
                trigger.score = Some(f64::from(*step));
                self.spend(&trigger);
                fired.push(trigger);
            }
        } else {
            self.pre_open(o, &mut fired);
        }
        self.strategy_search(o, &mut fired);
        if o.requests_queued > 0 && !o.open.contains(&TriggerKind::Request) {
            fired.push(Trigger::new(TriggerKind::Request, "lane_request", o.now));
        }
        if o.phase == Phase::Sealed && self.settings.review.seal && !self.sealed {
            self.sealed = true;
            fired.push(Trigger::new(TriggerKind::Seal, "session_sealed", o.now));
        }
        // After the seal, once the review has run or been skipped. It does
        // not wait for review text: a failed review still gets research.
        if o.phase == Phase::Sealed
            && o.after_close_due
            && !o.review_running
            && !self.after_close
            && !o.open.contains(&TriggerKind::Seal)
            && !fired
                .iter()
                .any(|trigger| trigger.kind == TriggerKind::Seal)
        {
            self.after_close = true;
            fired.push(Trigger::new(TriggerKind::AfterClose, "post_close", o.now));
        }
        fired.sort_by_key(|trigger| trigger.kind);
        fired
    }

    /// Rebuild what a restarted controller must not repeat from the
    /// session's lane jobs: the once-a-session triggers stay spent, the
    /// slot boundaries and loss steps stay spent across restarts. The jobs
    /// themselves wait in the store.
    pub(crate) fn restore<'t>(&mut self, fired: impl IntoIterator<Item = &'t Trigger>) {
        for trigger in fired {
            self.spend(trigger);
        }
    }

    fn spend(&mut self, trigger: &Trigger) {
        match (trigger.kind, trigger.reason.as_str()) {
            (TriggerKind::Schedule, name) => {
                if let Ok(slot) = name.parse::<SessionSlot>() {
                    self.slots.insert(slot);
                }
            }
            (TriggerKind::StrategyHealth, "losing") => {
                if let Some(step) = trigger.score {
                    let crossed = self.settings.desk.losing_steps_bps.iter();
                    self.losses
                        .extend(crossed.filter(|s| f64::from(**s) <= step));
                }
            }
            (TriggerKind::PreOpen, reason) => {
                // The pre-open options choice answers for the open slot.
                if reason == "choose_options" {
                    self.slots.insert(SessionSlot::Open);
                }
                self.pre_open.insert(reason.to_owned());
            }
            (TriggerKind::StrategySearch, _) => self.strategy_search = true,
            (TriggerKind::Seal, _) => self.sealed = true,
            (TriggerKind::AfterClose, _) => self.after_close = true,
            _ => {}
        }
    }

    /// Once a session, at `pre_open_minute` before the open: choose today's
    /// strategy while there is time to ask research for one.
    fn pre_open(&mut self, o: &Observation<'_>, fired: &mut Vec<Trigger>) {
        if o.phase == Phase::PreOpen
            && o.strategy_supervision
            && o.minute >= self.settings.desk.pre_open_minute
        {
            for (reason, enabled) in [
                ("choose_swing", o.swing),
                ("choose_strategy", true),
                ("choose_options", o.options.is_some()),
            ] {
                if enabled && !self.pre_open.contains(reason) {
                    let trigger = Trigger::new(TriggerKind::PreOpen, reason, o.now);
                    self.spend(&trigger);
                    fired.push(trigger);
                }
            }
        }
    }

    /// Once a session, from the pre-open turn or the open, when no accepted
    /// version runs: research replays references over recent sessions while
    /// desk makes the day's choice from what exists.
    fn strategy_search(&mut self, o: &Observation<'_>, fired: &mut Vec<Trigger>) {
        let due = fired.iter().any(|t| {
            t.kind == TriggerKind::PreOpen
                || (t.kind == TriggerKind::Schedule && t.reason == "open")
        });
        if due
            && o.strategy_supervision
            && !o.strategy_accepted
            && o.research_budget_left
            && !self.strategy_search
        {
            self.strategy_search = true;
            fired.push(Trigger::new(
                TriggerKind::StrategySearch,
                "no_accepted_strategy",
                o.now,
            ));
        }
    }
}
