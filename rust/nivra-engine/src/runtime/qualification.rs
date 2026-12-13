//! The nightly scoreboard and the qualification it derives.
//!
//! Once a session is sealed, the research loop's step calls [`step`] before
//! any research turn. Each call does one unit of work under the research
//! compute slot: one batch of cash intraday versions replayed on the
//! session's recorded quotes, one swing version's plan executed at the
//! session's official open, or the options versions replayed on their slots
//! of the session's recorded option tape. Once those batches finish, it
//! grades one applied desk choice per step. Shadow sessions score only
//! versions registered before the session opened. The rows feed each
//! promoted version's forward test in `autoresearch::promotion`, which
//! publishes the rungs the executor, the desk menu and the choice watch
//! read. A step that finds the rows already written does nothing, so a crash
//! or a restart resumes where it stopped. Paper only.
use crate::runtime::planner::PlannerConfig;
use crate::runtime::strategy_library::{self, Library};
use crate::runtime::{Config, Result};
use chrono::NaiveDate;
use nivra_core::book::{SessionSlot, SleeveId};
use nivra_core::finance::Amount;
use nivra_core::qualification::{
    self as rules, QualificationPolicy, RosterEntry, Rung, ScoreboardRow,
};
use nivra_store::market_archive::options::OptionTape;
use nivra_store::research_memory::Store;
use serde_json::json;
use std::collections::BTreeMap;

mod cash;
mod grade;
pub(crate) mod option_grade;
mod options;
mod swing;

pub(crate) use options::archive_tape as archive_option_tape;

/// Reads a sealed session's recorded option tape.
pub(crate) type OptionTapeReader<'a> = &'a mut dyn FnMut(NaiveDate) -> Result<OptionTape>;

/// A version in one sleeve: its strategy id and, for options, its slot.
type Key = (String, Option<SessionSlot>);

/// What one step did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Scored one batch of versions; step again.
    Scored(&'static str),
    /// Versions are left to score but cannot run now.
    Wait(&'static str),
    /// Every version due is scored; rungs are derived and published.
    Settled,
}

/// One unit of scoreboard work for `session`, then the rungs once none is
/// left. `stop` asks a running replay to end early; `option_tape` reads the
/// session's recorded option tape for options shadow rows and desk grades.
pub(crate) fn step(
    c: &Config,
    cfg: &PlannerConfig,
    store: &mut Store,
    session: NaiveDate,
    stop: &dyn Fn() -> bool,
    option_tape: OptionTapeReader<'_>,
    now: i64,
) -> Result<Outcome> {
    let policy = cfg.qualification_policy();
    let library = Library::at(strategy_library::root(c)?);
    let due = Due {
        c,
        cfg,
        library: &library,
        policy: &policy,
        tags: store.regime_tags(session)?,
        session,
        stop,
        now,
    };
    store.queue_seal(session)?;
    let mut waiting = None;
    for arena in nivra_core::research::ArenaId::ALL {
        for pending in store.pending_scores(arena, session)? {
            let batch = Due {
                session: pending,
                tags: store.regime_tags(pending)?,
                ..due
            };
            match batch.score_arena(arena, store, option_tape)? {
                Outcome::Settled => store.finish_scores(arena, pending)?,
                wait @ Outcome::Wait("scoreboard_data_unavailable" | "waiting_for_tape") => {
                    waiting = Some(wait);
                    break;
                }
                other => return Ok(other),
            }
        }
    }
    if let Some(wait) = waiting {
        return Ok(wait);
    }
    if let Some(outcome) = grade::step(&due, store, option_tape)? {
        return Ok(outcome);
    }
    Ok(Outcome::Settled)
}

/// What a scoring step reads.
struct Due<'a> {
    c: &'a Config,
    cfg: &'a PlannerConfig,
    library: &'a Library,
    policy: &'a QualificationPolicy,
    tags: Vec<String>,
    session: NaiveDate,
    stop: &'a dyn Fn() -> bool,
    now: i64,
}

impl Due<'_> {
    /// Process each arena in session order so a swing portfolio never skips a seal.
    fn score_arena(
        &self,
        arena: nivra_core::research::ArenaId,
        store: &mut Store,
        tape: OptionTapeReader<'_>,
    ) -> Result<Outcome> {
        let versions = match arena.sleeve() {
            SleeveId::CashIntraday => cash::due(self, store)?,
            SleeveId::CashSwing => swing::due(self, store)?,
            SleeveId::Options => options::due(self, store)?
                .into_iter()
                .filter(|(_, slot)| *slot == arena.slot())
                .map(|(id, _)| id)
                .collect(),
        };
        let Some(first) = versions.first() else {
            return Ok(Outcome::Settled);
        };
        let Some(_slot) = crate::runtime::harness::research::compute_slot(self.c)? else {
            return Ok(Outcome::Wait("research_compute_busy"));
        };
        match arena.sleeve() {
            SleeveId::CashIntraday => cash::score(self, store, &versions),
            SleeveId::CashSwing => swing::score(self, store, first),
            SleeveId::Options => {
                let keys = versions
                    .into_iter()
                    .map(|id| (id, arena.slot()))
                    .collect::<Vec<_>>();
                options::score(self, store, &keys, tape)
            }
        }
    }

    /// When the session opened: a version registered later was not frozen
    /// before it and is not scored on it.
    fn opened_ms(&self) -> i64 {
        nivra_core::time::ist_midnight_ms(self.session)
            + i64::from(self.c.execution.session_start_minute) * 60_000
    }

    /// The roster for `sleeve` that has no row for the session yet:
    /// `versions` are the versions that can run here, each with when it was
    /// registered, and `running` the ones the sleeve runs now.
    fn unscored(
        &self,
        store: &Store,
        sleeve: SleeveId,
        versions: Vec<(Key, i64)>,
        running: &[Key],
    ) -> Result<Vec<Key>> {
        let rungs: BTreeMap<Key, Rung> = self
            .library
            .rungs()?
            .rungs
            .into_iter()
            .filter(|r| r.sleeve == sleeve)
            .map(|r| ((r.version, r.slot), r.rung))
            .collect();
        // Rows before this session only, so each step on it picks the same
        // roster. Rows come in session order.
        let mut before: BTreeMap<Key, (u32, Amount)> = BTreeMap::new();
        for row in store.scores(sleeve)? {
            if row.session < self.session {
                let seen = before
                    .entry((row.version, row.slot))
                    .or_insert((0, row.net_pnl));
                *seen = (seen.0 + 1, row.net_pnl);
            }
        }
        let entries: Vec<RosterEntry> = versions
            .into_iter()
            .filter(|(_, registered_at_ms)| *registered_at_ms < self.opened_ms())
            .map(|(key, registered_at_ms)| {
                let seen = before.get(&key);
                RosterEntry {
                    rung: rungs.get(&key).copied().unwrap_or(Rung::Candidate),
                    running: running.contains(&key),
                    scored_sessions: seen.map_or(0, |seen| seen.0),
                    last_net_pnl: seen.map(|seen| seen.1),
                    registered_at_ms,
                    version: key.0,
                    slot: key.1,
                }
            })
            .collect();
        let scored = store.scored(sleeve, self.session)?;
        Ok(
            rules::roster(&entries, self.policy.scoreboard_max_versions as usize)
                .into_iter()
                .filter(|key| !scored.contains(key))
                .collect(),
        )
    }

    /// Log why a version's run failed on this session.
    fn note_failure(&self, version: &str, slot: Option<SessionSlot>, reason: &str) {
        crate::runtime::diagnostics::note(
            &self.c.directory,
            self.now,
            "failure",
            json!({"stage":"scoreboard","strategy_id":version,"slot":slot,
                "session":self.session,"reason":reason}),
        );
    }

    /// A row that could not grade the version on this session.
    fn inconclusive(&self, version: &Key, sleeve: SleeveId, reason: &str) -> ScoreboardRow {
        ScoreboardRow {
            version: version.0.clone(),
            sleeve,
            slot: version.1,
            session: self.session,
            evidence: match sleeve {
                SleeveId::CashSwing => rules::Evidence::SwingDryRun,
                SleeveId::CashIntraday => rules::Evidence::QuoteReplay,
                SleeveId::Options => rules::Evidence::OptionEvidence,
            },
            net_pnl: Amount::ZERO,
            trades: 0,
            drawdown_bps: 0,
            actions: 0,
            refusals: 0,
            calls: 0,
            failures: 0,
            regime_tags: self.tags.clone(),
            inconclusive: Some(reason.to_owned()),
            report_sha256: None,
            recorded_at_ms: self.now,
        }
    }
}

/// A transient failure the next step retries instead of recording.
fn transient(code: &str) -> bool {
    code.starts_with("archive_") || code == "research_compute_busy"
}
