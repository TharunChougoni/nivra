//! One qualification lifecycle for every sleeve's strategy versions.
//!
//! A registered version has passed its sleeve's backtest and holdout rungs and
//! starts as a [`Rung::Candidate`]. The nightly scoreboard records one
//! [`ScoreboardRow`] for each version, sleeve, options slot and session it ran in
//! shadow. [`derive`] folds those rows into the rung the version has reached:
//! [`Rung::Eligible`] after the sleeve's configured number of clean shadow
//! sessions, [`Rung::Retired`] when a candidate fails too many shadow sessions
//! first, and [`Rung::Demoted`] when an eligible version later breaches the
//! demotion rule. Only an eligible version reaches the desk menu or runs on
//! paper. The rungs before shadow differ per sleeve; the evidence that fills a
//! row is named by [`Evidence`]. Paper only.
use crate::book::{SessionSlot, SleeveId};
use crate::finance::Amount;
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;

const BPS: u128 = 10_000;

/// Clean shadow sessions each sleeve needs before a version is eligible.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ShadowSessions {
    pub options: u32,
    pub cash_intraday: u32,
    pub cash_swing: u32,
}

impl Default for ShadowSessions {
    fn default() -> Self {
        Self {
            options: 1,
            cash_intraday: 1,
            cash_swing: 1,
        }
    }
}

impl ShadowSessions {
    pub fn of(&self, sleeve: SleeveId) -> u32 {
        match sleeve {
            SleeveId::Options => self.options,
            SleeveId::CashIntraday => self.cash_intraday,
            SleeveId::CashSwing => self.cash_swing,
        }
    }
}

/// When an eligible version is demoted on a later shadow or paper session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Demote {
    /// Strategy failures above this share of calls, in bps, demote.
    pub max_failure_bps: u32,
    /// A drawdown above this multiple of the version's holdout drawdown
    /// demotes.
    pub drawdown_multiple_of_holdout: f64,
    /// The drawdown limit is never below this, in bps of the sleeve's capital,
    /// so a holdout with no drawdown cannot demote on the first loss.
    pub min_drawdown_bps: u32,
    /// A swing version's drawdown is the largest fall of its summed shadow
    /// P&L within its latest this many sessions, not one session's close.
    pub swing_drawdown_sessions: u32,
}

impl Default for Demote {
    fn default() -> Self {
        Self {
            max_failure_bps: 100,
            drawdown_multiple_of_holdout: 1.5,
            min_drawdown_bps: 100,
            swing_drawdown_sessions: 10,
        }
    }
}

impl Demote {
    /// The drawdown above which an eligible version is demoted, in bps.
    /// None when the version has no holdout drawdown on record: there is
    /// nothing to compare a drawdown with, and only failures demote it.
    pub fn drawdown_limit_bps(&self, holdout_drawdown_bps: Option<u64>) -> Option<u64> {
        let scaled = (holdout_drawdown_bps? as f64 * self.drawdown_multiple_of_holdout).ceil();
        Some((scaled as u64).max(u64::from(self.min_drawdown_bps)))
    }
}

/// What an eligible version's later sessions are judged against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Baseline {
    /// Its holdout's worst drawdown, in bps; `None` when none is on record.
    pub holdout_drawdown_bps: Option<u64>,
    /// The sleeve's capital, the base of a drawdown in bps.
    pub capital: Amount,
}

/// `amount` in whole bps of `capital`, floored and never negative.
pub fn bps_of(amount: Amount, capital: Amount) -> u64 {
    amount
        .checked_mul(Amount::from_integer(10_000))
        .and_then(|scaled| scaled.checked_floor_ratio(capital))
        .map_or(0, |bps| u64::try_from(bps.max(0)).unwrap_or(u64::MAX))
}

/// The planner's `strategy_qualification` block.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct QualificationPolicy {
    pub shadow_sessions: ShadowSessions,
    /// Versions the nightly scoreboard replays per sleeve and session.
    pub scoreboard_max_versions: u32,
    /// Refused actions above this share of a session's actions, in bps, make
    /// the session unclean.
    pub max_refusal_bps: u32,
    /// Shadow sessions with a strategy failure that retire a candidate before
    /// it is eligible, so it stops taking the scoreboard's places.
    pub retire_after_failed_sessions: u32,
    pub demote: Demote,
}

impl Default for QualificationPolicy {
    fn default() -> Self {
        Self {
            shadow_sessions: ShadowSessions::default(),
            scoreboard_max_versions: 10,
            max_refusal_bps: 2_000,
            retire_after_failed_sessions: 3,
            demote: Demote::default(),
        }
    }
}

impl QualificationPolicy {
    pub fn validate(&self) -> Result<(), &'static str> {
        let s = &self.shadow_sessions;
        let d = &self.demote;
        if [s.options, s.cash_intraday, s.cash_swing]
            .iter()
            .any(|n| !(1..=60).contains(n))
            || !(1..=50).contains(&self.scoreboard_max_versions)
            || self.max_refusal_bps > 10_000
            || !(1..=60).contains(&self.retire_after_failed_sessions)
            || d.max_failure_bps > 10_000
            || !d.drawdown_multiple_of_holdout.is_finite()
            || !(1.0..=100.0).contains(&d.drawdown_multiple_of_holdout)
            || !(1..=10_000).contains(&d.min_drawdown_bps)
            || !(1..=60).contains(&d.swing_drawdown_sessions)
        {
            return Err("strategy_qualification_invalid");
        }
        Ok(())
    }

    /// Why one session is not a clean shadow run, or `Ok` when it is. A clean
    /// run is conclusive, has no strategy failure and keeps its refusals
    /// within `max_refusal_bps`. P&L is recorded, never graded here.
    pub fn clean(&self, row: &ScoreboardRow) -> Result<(), &'static str> {
        if row.inconclusive.is_some() {
            Err(INCONCLUSIVE)
        } else if row.failures > 0 {
            Err("shadow_strategy_failures")
        } else if u128::from(row.refusals) * BPS
            > u128::from(row.actions) * u128::from(self.max_refusal_bps)
        {
            Err("shadow_refusals_over_limit")
        } else {
            Ok(())
        }
    }
}

const INCONCLUSIVE: &str = "shadow_session_inconclusive";

/// Actions and refusals from a quote replay's count of each action outcome.
/// A fill or an exit revision is applied and anything else refused, except a
/// buy the sleeve had no room for: a full sleeve refuses those on every call
/// until an exit frees room, so, as in live strategy health, they count
/// neither way.
pub fn replay_actions<'a>(outcomes: impl IntoIterator<Item = (&'a str, u64)>) -> (u64, u64) {
    let (mut actions, mut refusals) = (0, 0);
    for (outcome, count) in outcomes {
        if crate::decision::is_capacity_outcome(outcome) {
            continue;
        }
        actions += count;
        if !matches!(outcome, "filled" | "exit_revised") {
            refusals += count;
        }
    }
    (actions, refusals)
}

/// What produced a scoreboard row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Evidence {
    /// The cash intraday version replayed on the session's recorded quotes.
    QuoteReplay,
    /// The swing version's plan, frozen at the previous close, executed at the
    /// session's official open: sells first, sale credit and shortfall.
    SwingDryRun,
    /// An options version replayed on the slot's recorded option tape.
    OptionEvidence,
}

impl Evidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::QuoteReplay => "quote_replay",
            Self::SwingDryRun => "swing_dry_run",
            Self::OptionEvidence => "option_evidence",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        [Self::QuoteReplay, Self::SwingDryRun, Self::OptionEvidence]
            .into_iter()
            .find(|evidence| evidence.as_str() == text)
    }
}

/// One version's shadow result on one session. `slot` is the options slot,
/// `None` for the cash sleeves.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScoreboardRow {
    pub version: String,
    pub sleeve: SleeveId,
    pub slot: Option<SessionSlot>,
    pub session: NaiveDate,
    pub evidence: Evidence,
    /// After costs, what is still held valued at its last mark.
    pub net_pnl: Amount,
    /// Closed round trips, or fills for a swing dry run.
    pub trades: u64,
    /// Worst drawdown, in bps of the sleeve's capital.
    pub drawdown_bps: u64,
    /// Actions or orders the run submitted, and how many were refused.
    pub actions: u64,
    pub refusals: u64,
    /// Strategy calls, and how many failed.
    pub calls: u64,
    pub failures: u64,
    pub regime_tags: Vec<String>,
    /// Why the session cannot grade the version: its data did not cover the
    /// version, or the run could not start. `None` when it can.
    pub inconclusive: Option<String>,
    /// The kept replay report, when one exists.
    pub report_sha256: Option<String>,
    pub recorded_at_ms: i64,
}

impl ScoreboardRow {}

/// How far a version has qualified.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rung {
    /// Registered after its backtest and holdout; shadow sessions pending.
    Candidate,
    /// Graduated its forward test: on the desk menu and may run on paper.
    Eligible,
    /// Still in its forward test, offered on the desk menu because its arena
    /// has no eligible version.
    Probation,
    /// Breached the demotion rule after it was eligible.
    Demoted,
    /// Failed `retire_after_failed_sessions` shadow sessions as a candidate.
    Retired,
}

impl Rung {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Candidate => "candidate",
            Self::Eligible => "eligible",
            Self::Probation => "probation",
            Self::Demoted => "demoted",
            Self::Retired => "retired",
        }
    }

    /// Whether the desk may select the version and the executor run it.
    pub fn qualified(self) -> bool {
        matches!(self, Self::Eligible | Self::Probation)
    }

    pub fn parse(text: &str) -> Option<Self> {
        [
            Self::Candidate,
            Self::Eligible,
            Self::Probation,
            Self::Demoted,
            Self::Retired,
        ]
        .into_iter()
        .find(|rung| rung.as_str() == text)
    }
}

/// One version the nightly scoreboard could replay: registered before the
/// session, and neither disabled nor refused here.
#[derive(Clone, Debug)]
pub struct RosterEntry {
    pub version: String,
    /// The options slot it runs in; `None` for the cash sleeves. One strategy
    /// id may be registered for several slots, each graded on its own.
    pub slot: Option<SessionSlot>,
    pub rung: Rung,
    /// A version the sleeve runs now: the cash sleeves run one, the options
    /// sleeve one per slot.
    pub running: bool,
    pub registered_at_ms: i64,
    /// Sessions it was scored on before this one.
    pub scored_sessions: u32,
    /// Its most recent scoreboard result before this session, if any.
    pub last_net_pnl: Option<Amount>,
}

/// Which versions of one sleeve the scoreboard replays, at most `max`: the
/// running versions first, then half the other slots (rounded up) for
/// candidates with the fewest scored sessions, the newest first among equals,
/// then eligible versions by their last result. A class that cannot fill its
/// slots leaves them to the other. Demoted and retired versions are not
/// replayed. The caller leaves out versions that cannot run here before the
/// cut, so they never take a place. The inputs describe the versions before
/// the session, so every step on one session picks the same roster.
pub fn roster(entries: &[RosterEntry], max: usize) -> Vec<(String, Option<SessionSlot>)> {
    let live: Vec<&RosterEntry> = entries
        .iter()
        .filter(|e| matches!(e.rung, Rung::Candidate | Rung::Eligible | Rung::Probation))
        .collect();
    let mut running: Vec<&RosterEntry> = live.iter().copied().filter(|e| e.running).collect();
    running.truncate(max);
    let mut candidates: Vec<&RosterEntry> = live
        .iter()
        .copied()
        .filter(|e| !e.running && e.rung == Rung::Candidate)
        .collect();
    candidates.sort_by(|a, b| {
        (
            a.scored_sessions,
            Reverse(a.registered_at_ms),
            &a.version,
            a.slot,
        )
            .cmp(&(
                b.scored_sessions,
                Reverse(b.registered_at_ms),
                &b.version,
                b.slot,
            ))
    });
    let mut eligible: Vec<&RosterEntry> = live
        .iter()
        .copied()
        .filter(|e| !e.running && e.rung == Rung::Eligible)
        .collect();
    eligible.sort_by(|a, b| {
        b.last_net_pnl
            .cmp(&a.last_net_pnl)
            .then_with(|| (a.registered_at_ms, &a.version).cmp(&(b.registered_at_ms, &b.version)))
    });
    let open = max - running.len();
    let eligible_slots = (open - open.div_ceil(2).min(candidates.len())).min(eligible.len());
    candidates.truncate(open - eligible_slots);
    eligible.truncate(eligible_slots);
    running
        .into_iter()
        .chain(candidates)
        .chain(eligible)
        .map(|entry| (entry.version.clone(), entry.slot))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_policy_validates_and_the_roster_orders_versions() {
        let policy = QualificationPolicy::default();
        assert_eq!(Rung::parse("retired"), Some(Rung::Retired));
        assert_eq!(Rung::parse("probation"), Some(Rung::Probation));
        assert!(Rung::Probation.qualified() && !Rung::Candidate.qualified());
        assert!(policy.validate().is_ok());
        let fragment: serde_json::Value = serde_json::from_str(include_str!(
            "../../../packaging/rust/strategy-qualification.fragment.json"
        ))
        .unwrap();
        let shipped: QualificationPolicy =
            serde_json::from_value(fragment["strategy_qualification"].clone()).unwrap();
        assert_eq!(shipped, policy);
        let mut zero = policy.clone();
        zero.shadow_sessions.cash_swing = 0;
        assert_eq!(zero.validate(), Err("strategy_qualification_invalid"));
        let mut never = policy.clone();
        never.retire_after_failed_sessions = 0;
        assert_eq!(never.validate(), Err("strategy_qualification_invalid"));

        // The roster runs the incumbent, then keeps half the other slots for
        // candidates, fewest scored sessions first, and fills the rest with
        // eligible versions by result; demoted versions are not replayed.
        let entry = |version: &str, rung, running, scored_sessions, net: Option<i64>| RosterEntry {
            version: version.into(),
            slot: None,
            rung,
            running,
            registered_at_ms: 0,
            scored_sessions,
            last_net_pnl: net.map(Amount::from_integer),
        };
        let entries = [
            entry("seen", Rung::Candidate, false, 2, None),
            entry("new", Rung::Candidate, false, 0, None),
            entry("weak", Rung::Eligible, false, 9, Some(-5)),
            entry("strong", Rung::Eligible, false, 9, Some(9)),
            entry("demoted", Rung::Demoted, false, 9, Some(100)),
            entry("retired", Rung::Retired, false, 3, None),
            entry("live", Rung::Eligible, true, 9, Some(-50)),
        ];
        let names = |picked: Vec<(String, Option<SessionSlot>)>| -> Vec<String> {
            picked.into_iter().map(|(version, _)| version).collect()
        };
        assert_eq!(
            names(roster(&entries, 10)),
            ["live", "new", "seen", "strong", "weak"]
        );
        assert_eq!(names(roster(&entries, 3)), ["live", "new", "strong"]);
        assert_eq!(names(roster(&entries, 2)), ["live", "new"]);
        // Ten eligible versions never crowd a new candidate out.
        let mut crowded: Vec<RosterEntry> = (0..12)
            .map(|i| entry(&format!("e{i:02}"), Rung::Eligible, false, 9, Some(i)))
            .collect();
        crowded.push(entry("fresh", Rung::Candidate, false, 0, None));
        let picked = names(roster(&crowded, 10));
        assert_eq!(picked.len(), 10);
        assert_eq!(picked[0], "fresh");
        assert_eq!(picked[1], "e11");
        // The options sleeve runs one version per slot: each is replayed
        // first, so a running version is always graded.
        // The newest of the candidates with the fewest sessions goes first, so
        // a fresh version is never queued behind older ones. One id
        // registered for two slots is two entries.
        let in_slot = |version, slot, rung, running, scored, at| RosterEntry {
            slot: Some(slot),
            registered_at_ms: at,
            ..entry(version, rung, running, scored, None)
        };
        let slots = [
            in_slot("v", SessionSlot::Open, Rung::Eligible, true, 9, 0),
            in_slot("v", SessionSlot::Midday, Rung::Eligible, true, 9, 0),
            in_slot("old", SessionSlot::Open, Rung::Candidate, false, 0, 1),
            in_slot("v", SessionSlot::Afternoon, Rung::Candidate, false, 0, 5),
            in_slot("e", SessionSlot::Open, Rung::Eligible, false, 9, 0),
        ];
        assert_eq!(
            roster(&slots, 4),
            [
                ("v".to_owned(), Some(SessionSlot::Open)),
                ("v".to_owned(), Some(SessionSlot::Midday)),
                ("v".to_owned(), Some(SessionSlot::Afternoon)),
                ("e".to_owned(), Some(SessionSlot::Open)),
            ]
        );
    }
}
