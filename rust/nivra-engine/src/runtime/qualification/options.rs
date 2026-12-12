//! Options shadow sessions: each version replayed on its slot of the
//! session's recorded option tape by the `option_evidence` replayer, on the
//! live execution rules. The tape is read once per pass and every version due
//! is replayed in that pass. A replay that cannot run records an inconclusive
//! row with one failure, so the night does not retry it and repeated ones
//! retire a candidate.
use super::{Due, Key, OptionTapeReader, Outcome, transient};
use crate::runtime::strategy_library::{choice, options::OptionsEntry};
use crate::runtime::{Config, Result};
use chrono::NaiveDate;
use nivra_core::book::{SessionSlot, SleeveId};
use nivra_core::finance::Amount;
use nivra_core::market::Segment;
use nivra_core::qualification::ScoreboardRow;
use nivra_luau::luau::action::ActionBudget;
use nivra_research::option_backtest::Strategy;
use nivra_research::option_evidence::{self, Policy, Request};
use nivra_store::market_archive::options::OptionTape;
use nivra_store::research_memory::Store;

const SLEEVE: SleeveId = SleeveId::Options;

/// The options versions still to score on the session, in roster order. None
/// when the options sleeve is off or there is no market archive to hold its
/// tape. A version whose review, entry, source or report cannot be read is
/// kept, so its replay records why and repeated failures retire it.
pub(super) fn due(due: &Due<'_>, store: &Store) -> Result<Vec<Key>> {
    if !due.c.nifty_options.enabled || due.c.market_archive.is_none() {
        return Ok(Vec::new());
    }
    let roster = due.library.options_roster()?;
    let mut versions = Vec::new();
    for entry in roster.entries {
        if !matches!(due.library.options_refusal(&entry), Ok(Some(_))) {
            versions.push((
                (entry.strategy_id, Some(entry.slot)),
                entry.registered_at_ms,
            ));
        }
    }
    // An entry file that cannot be read was still registered before now.
    for broken in roster.broken {
        versions.push((
            (broken.strategy_id, Some(broken.slot)),
            broken.registered_at_ms.unwrap_or(0),
        ));
    }
    // The version each slot runs is always scored, so it can be demoted.
    let policy = due.cfg.sleeve_policy(SLEEVE).ok();
    let running: Vec<Key> = SessionSlot::ALL
        .into_iter()
        .filter_map(|slot| {
            let policy = policy.as_ref()?.with_slot(Some(slot));
            let running = choice::choose(due.library, &policy).ok()?.running?;
            Some((running.run_id(), Some(slot)))
        })
        .collect();
    due.unscored(store, SLEEVE, versions, &running)
}

/// Replay every version in `versions` on its slot of the session's tape and
/// record a row for each. Waits, recording nothing, while the archive cannot
/// be read; a tape that cannot be read for any other reason records every
/// version inconclusive.
pub(super) fn score(
    due: &Due<'_>,
    store: &mut Store,
    versions: &[Key],
    tape: OptionTapeReader<'_>,
) -> Result<Outcome> {
    let tape = match tape(due.session) {
        Ok(tape) => tape,
        Err(error) => {
            let code = crate::runtime::failure_code(error.as_ref());
            if transient(&code) {
                return Ok(Outcome::Wait("scoreboard_data_unavailable"));
            }
            for version in versions {
                store.record_score(&due.inconclusive(version, SLEEVE, &code))?;
            }
            return Ok(Outcome::Scored("scoreboard_options"));
        }
    };
    let opening = opening(due.c, due.session)?;
    // The call deadline the paper sleeve runs the version under.
    let budget = due.cfg.effective_strategy_worker().budget();
    for version in versions {
        if (due.stop)() {
            return Ok(Outcome::Wait("decision_preempted"));
        }
        let row = match replay(due, version, &tape, budget, opening) {
            Ok(row) => row,
            Err(error) => {
                let reason = crate::runtime::harness::failure_reason(error.as_ref());
                due.note_failure(&version.0, version.1, &reason);
                ScoreboardRow {
                    failures: 1,
                    ..due.inconclusive(version, SLEEVE, &reason)
                }
            }
        };
        store.record_score(&row)?;
    }
    Ok(Outcome::Scored("scoreboard_options"))
}

/// Read a sealed session's option tape from the archive.
pub(crate) fn archive_tape(c: &Config, session: NaiveDate) -> Result<OptionTape> {
    let mut db = crate::runtime::market_archive::open(c)?;
    nivra_store::market_archive::options::option_tape(&mut db, session)
}

/// The options sleeve's ledger equity when `session` opened: the paper
/// book's sleeve baseline while the book still belongs to that session, as
/// it does until the next morning's rollover, and the configured capital
/// otherwise.
fn opening(c: &Config, session: NaiveDate) -> Result<Amount> {
    let capital = c.sleeves.options.capital;
    let path = c.directory.join("paper.sqlite");
    if !path.exists() {
        return Ok(capital);
    }
    let db = crate::runtime::open_book_current_read_only(&path)?;
    db.busy_timeout(std::time::Duration::from_millis(2_000))?;
    Ok(
        match crate::runtime::book_db::sleeve_opening(&db, SLEEVE)? {
            Some((day, equity)) if day.naive_date() == session => equity,
            _ => capital,
        },
    )
}

/// Replay one version on its slot of `tape`, as its scoreboard row.
fn replay(
    due: &Due<'_>,
    (id, slot): &Key,
    tape: &OptionTape,
    budget: ActionBudget,
    opening: Amount,
) -> Result<ScoreboardRow> {
    let c = due.c;
    let slot = slot.ok_or("option_slot_missing")?;
    let entry: OptionsEntry = due
        .library
        .options_entry_for_slot(slot, id)?
        .ok_or("strategy_not_found")?;
    let strategy = Strategy {
        source: String::from_utf8(due.library.source_bytes(&entry.source_sha256)?)?,
        params: entry.params.clone(),
    };
    let sleeve = &c.sleeves.options;
    let policy = Policy {
        fees: c
            .paper_costs_by_segment
            .get(&Segment::NseFo)
            .ok_or("option_costs_unavailable")?
            .clone(),
        sizing: sleeve.sizing.clone(),
        opening,
        loss_bps: sleeve.loss_bps,
        session_start_minute: c.execution.session_start_minute,
        slot: sleeve.slot_schedule.window(entry.slot),
    };
    let request = Request {
        strategy: &strategy,
        policy: &policy,
        budget,
    };
    let mut row = option_evidence::replay(tape, &request)?.row(&entry.strategy_id, due.now);
    row.regime_tags.clone_from(&due.tags);
    Ok(row)
}
