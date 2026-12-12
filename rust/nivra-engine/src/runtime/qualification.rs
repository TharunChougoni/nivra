//! The nightly scoreboard and the qualification it derives.
//!
//! Once a session is sealed, the research loop's step calls [`step`] before
//! any research turn. Each call does one unit of work under the research
//! compute slot: one batch of cash intraday versions replayed on the
//! session's recorded quotes, one swing version's plan executed at the
//! session's official open, or the options versions replayed on their slots
//! of the session's recorded option tape. Once those batches finish, it
//! grades one applied desk choice per step. Shadow sessions score only
//! versions registered before the session opened. Once scoring and grading
//! finish, the worker derives the rungs in `research.sqlite` and publishes
//! them to the library's
//! `qualification.json`, which the executor, the desk menu and the choice
//! watch read. A step that finds the rows already written does nothing, so a
//! crash or a restart resumes where it stopped. Paper only.
use crate::runtime::planner::PlannerConfig;
use crate::runtime::strategy_library::qualification::{PublishedRung, Rungs};
use crate::runtime::strategy_library::{self, Library};
use crate::runtime::{Config, Result};
use chrono::NaiveDate;
use nivra_core::book::{SessionSlot, SleeveId};
use nivra_core::finance::Amount;
use nivra_core::qualification::{
    self as rules, Baseline, QualificationPolicy, RosterEntry, Rung, ScoreboardRow,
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
    let cash = cash::due(&due, store)?;
    let swing = swing::due(&due, store)?;
    let options = options::due(&due, store)?;
    if !cash.is_empty() || !swing.is_empty() || !options.is_empty() {
        let Some(_slot) = crate::runtime::harness::research::compute_slot(c)? else {
            return Ok(Outcome::Wait("research_compute_busy"));
        };
        if !cash.is_empty() {
            return cash::score(&due, store, &cash);
        }
        if let Some(version) = swing.first() {
            return swing::score(&due, store, version);
        }
        return options::score(&due, store, &options, option_tape);
    }
    if let Some(outcome) = grade::step(&due, store, option_tape)? {
        return Ok(outcome);
    }
    settle(c, store, &library, &policy, now)?;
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
        let rungs: BTreeMap<Key, Rung> = store
            .qualifications()?
            .into_iter()
            .filter(|r| r.sleeve == sleeve)
            .map(|r| ((r.version, r.slot), r.qualification.rung))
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

/// Derive every version's rung from its rows, keep it in the store and
/// publish every stored rung to the library.
fn settle(
    c: &Config,
    store: &mut Store,
    library: &Library,
    policy: &QualificationPolicy,
    now: i64,
) -> Result<()> {
    let capital = c.sleeves.cash_intraday.capital;
    let intraday: Vec<(Key, Option<u64>)> = library
        .entries()?
        .into_iter()
        .map(|entry| {
            let holdout = serde_json::from_value::<Amount>(entry.summary["worst_drawdown"].clone())
                .ok()
                .filter(|_| capital > Amount::ZERO)
                .map(|drawdown| rules::bps_of(drawdown, capital));
            ((entry.strategy_id, None), holdout)
        })
        .collect();
    let swing: Vec<(Key, Option<u64>)> = library
        .swing_entries()?
        .into_iter()
        .map(|entry| {
            let holdout = library.swing_holdout_drawdown_bps(&entry);
            ((entry.strategy_id, None), holdout)
        })
        .collect();
    // An options version's baseline is its accepted backtest's worst
    // drawdown at the normal spread. One that no longer loads has none, but
    // still takes its rung from its failed rows.
    let roster = library.options_roster()?;
    let options: Vec<(Key, Option<u64>)> = roster
        .entries
        .into_iter()
        .map(|entry| {
            let holdout = entry.summary["normal_spread"]["max_drawdown_bps"].as_u64();
            ((entry.strategy_id, Some(entry.slot)), holdout)
        })
        .chain(
            roster
                .broken
                .into_iter()
                .map(|broken| ((broken.strategy_id, Some(broken.slot)), None)),
        )
        .collect();
    for (sleeve, versions) in [
        (SleeveId::CashIntraday, intraday),
        (SleeveId::CashSwing, swing),
        (SleeveId::Options, options),
    ] {
        let rows = store.scores(sleeve)?;
        for ((version, slot), holdout_drawdown_bps) in versions {
            let mine: Vec<ScoreboardRow> = rows
                .iter()
                .filter(|row| row.version == version && row.slot == slot)
                .cloned()
                .collect();
            let baseline = Baseline {
                holdout_drawdown_bps,
                capital: c.sleeves.terms(sleeve).capital,
            };
            let q = rules::derive(policy, sleeve, &baseline, &mine);
            store.set_qualification(&version, sleeve, slot, &q, now)?;
        }
    }
    // Every stored rung is published, the options slots' included.
    let rungs = store
        .qualifications()?
        .into_iter()
        .map(|r| PublishedRung {
            version: r.version,
            sleeve: r.sleeve,
            slot: r.slot,
            rung: r.qualification.rung,
            reason: r.qualification.reason,
            clean_sessions: r.qualification.clean_sessions,
            required_sessions: r.qualification.required_sessions,
            at_ms: r.at_ms,
        })
        .collect();
    library.publish_rungs(&Rungs::new(rungs))?;
    Ok(())
}
