//! The desk's durable mailbox. A desk turn never touches the book: each
//! `strategy_select` of a turn that completed ok becomes a `pending` row in
//! `desk_decision`. At the top of a pass the controller applies or refuses
//! every pending row. It refuses one whose session ended, whose window
//! closed, whose sleeve's writer generation moved since the desk read it, or
//! that the book, the risk latches, the strategy library's eligibility or
//! the owner's controls no longer allow. The book records the applied switch
//! with the decision id in the transaction that checks the generation; the
//! research row is reconciled by that id.
use super::service::record_selection;
use super::tools::Selection;
use crate::runtime::planner::PlannerConfig;
use crate::runtime::strategy_library::{self, Library, Resolved, choice::ChoicePolicy};
use crate::runtime::{Config, Connection, Result, failure_code};
use nivra_core::book::{SessionSlot, SleeveId};
use nivra_core::execution::Portfolio;
use nivra_store::research_memory::{DecisionEnd, DeskDecision, NewDeskDecision, Store};
use nivra_store::sleeve_writer::{self, DeskSwitch};
use serde_json::json;
use std::collections::BTreeMap;

/// What a desk turn's decisions carry besides the choice itself: the job
/// that asked, the generation of each sleeve's writer when the desk read the
/// book, and until when a decision may still apply.
#[derive(Clone, Debug, Default)]
pub(crate) struct DecisionTerms {
    pub job_id: Option<i64>,
    pub trigger: String,
    pub menu_sha256: Option<String>,
    pub generations: BTreeMap<SleeveId, i64>,
    pub valid_until_ms: i64,
}

impl DecisionTerms {
    /// Each sleeve's writer generation as the book holds it now; 0 for a
    /// sleeve never assigned or a book not created yet.
    pub(crate) fn read_generations(book: Option<&Connection>) -> Result<BTreeMap<SleeveId, i64>> {
        let mut generations = BTreeMap::new();
        for sleeve in SleeveId::ALL {
            let generation = match book {
                Some(db) => sleeve_writer::generation(db, sleeve)?,
                None => 0,
            };
            generations.insert(sleeve, generation);
        }
        Ok(generations)
    }
}

fn store(c: &Config) -> Result<Store> {
    Ok(Store::open(&crate::runtime::autoresearch::research_root(
        c,
    )?)?)
}

/// Post one validated `strategy_select` as a pending decision.
pub(crate) fn post(
    c: &Config,
    terms: &DecisionTerms,
    turn_id: &str,
    (sleeve, slot): (SleeveId, Option<SessionSlot>),
    selection: &Selection,
    now: i64,
) -> Result<DeskDecision> {
    Ok(store(c)?.post_decision(&NewDeskDecision {
        session: c.session,
        sleeve: sleeve.as_str(),
        slot: slot.map(SessionSlot::as_str),
        job_id: terms.job_id,
        turn_id,
        trigger: &terms.trigger,
        menu_sha256: terms.menu_sha256.as_deref(),
        choice: selection.strategy_id.as_deref(),
        rationale: if selection.reason.is_empty() {
            "no reason given"
        } else {
            &selection.reason
        },
        expected_outcome: None,
        generation: terms.generations.get(&sleeve).copied().unwrap_or(0),
        valid_until_ms: terms.valid_until_ms,
        now_ms: now,
    })?)
}

/// What the controller applies decisions against.
pub(crate) struct Book<'a> {
    pub c: &'a Config,
    pub cfg: &'a PlannerConfig,
    pub db: &'a mut Connection,
    pub portfolio: &'a Portfolio,
    pub now: i64,
}

/// Apply or refuse every pending decision, oldest first. Returns how many
/// were settled. An empty mailbox costs one read and writes nothing.
pub(crate) fn apply_pending(store: &mut Store, book: &mut Book<'_>) -> Result<usize> {
    let pending = store.pending_decisions()?;
    for decision in &pending {
        let code = apply(book, decision).err();
        let end = match code.as_deref() {
            None => DecisionEnd::Applied,
            Some(code) => DecisionEnd::Refused(code),
        };
        // The book's record is the truth: a crash before this line leaves the
        // row pending, and the next pass reconciles it from `desk_applied`.
        store.settle_decision(decision.id, end, book.now)?;
        super::service::append(
            book.c,
            "triggers.ndjson",
            &json!({"event":"desk_decision","lane":super::Lane::Desk,"at_ms":book.now,
                "decision_id":decision.id,"sleeve":decision.sleeve,"slot":decision.slot,
                "turn_id":decision.turn_id,"choice":decision.choice,
                "state":if code.is_some() {"refused"} else {"applied"},"refusal":code}),
        )?;
    }
    Ok(pending.len())
}

/// Apply one decision, or the snake_case code that refuses it.
fn apply(book: &mut Book<'_>, d: &DeskDecision) -> std::result::Result<(), String> {
    let applied = sleeve_writer::applied(book.db, d.id)
        .map_err(|_| "desk_decision_book_unavailable".to_owned())?;
    if applied {
        return Ok(());
    }
    if d.session != book.c.session {
        return Err("desk_decision_session_ended".to_owned());
    }
    if book.now > d.valid_until_ms {
        return Err("desk_decision_out_of_window".to_owned());
    }
    let sleeve: SleeveId = d
        .sleeve
        .parse()
        .map_err(|_| "desk_decision_invalid".to_owned())?;
    let slot = d
        .slot
        .as_deref()
        .map(str::parse::<SessionSlot>)
        .transpose()
        .map_err(|_| "desk_decision_invalid".to_owned())?;
    let p = book.portfolio;
    if p.halted || p.stopped || p.closed {
        return Err("desk_decision_book_not_trading".to_owned());
    }
    if p.risk
        .as_ref()
        .is_some_and(|risk| risk.latches.iter().any(|latch| latch.blocks(sleeve)))
    {
        return Err("desk_decision_risk_latched".to_owned());
    }
    let policy = book
        .cfg
        .sleeve_policy(sleeve)
        .map_err(|_| "desk_decision_policy_unavailable".to_owned())?
        .with_slot(slot);
    let library = Library::at(
        strategy_library::root(book.c)
            .map_err(|_| "desk_decision_library_unavailable".to_owned())?,
    );
    // The menu, eligibility and the owner's controls as the library holds
    // them now.
    library
        .check_lane_choice(d.choice.as_deref(), &policy)
        .map_err(|error| failure_code(error.as_ref()))?;
    let cash_record = match sleeve {
        SleeveId::CashIntraday => Some(cash_choice(book, &library, &policy, d)?),
        SleeveId::Options | SleeveId::CashSwing => None,
    };
    let tx = book
        .db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|_| "desk_decision_book_unavailable".to_owned())?;
    if let Some(refusal) = sleeve_writer::record_switch(
        &tx,
        &DeskSwitch {
            decision_id: d.id,
            sleeve,
            slot: d.slot.as_deref(),
            choice: d.choice.as_deref(),
            generation: d.generation,
            now_ms: book.now,
        },
    )
    .map_err(|_| "desk_decision_book_unavailable".to_owned())?
    {
        return Err(refusal.to_owned());
    }
    tx.commit()
        .map_err(|_| "desk_decision_book_unavailable".to_owned())?;
    let selected: Result<Resolved> = library.select_by_lane(
        d.choice.as_deref(),
        &policy,
        &d.rationale,
        Some(&d.turn_id),
        book.now,
    );
    if let Err(error) = selected {
        let forgotten = book
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .and_then(|tx| {
                sleeve_writer::forget_switch(&tx, d.id)?;
                tx.commit()
            });
        if forgotten.is_err() {
            return Err("desk_decision_book_unavailable".to_owned());
        }
        return Err(failure_code(error.as_ref()));
    }
    if let Some(record) = cash_record {
        record_selection(book.c, &record).map_err(|_| "desk_decision_record_failed".to_owned())?;
    }
    Ok(())
}

/// The cash sleeve takes a desk choice through the host's own rotation rule:
/// a switch the rule holds for a comparison is refused, and the selection
/// record names the turn either way.
fn cash_choice(
    book: &Book<'_>,
    library: &Library,
    policy: &ChoicePolicy,
    d: &DeskDecision,
) -> std::result::Result<crate::runtime::strategy_rotation::selection::SelectionRecord, String> {
    use crate::runtime::strategy_rotation::selection::{Decision, is_session_boundary};
    use crate::runtime::strategy_rotation::{self, Book as RotationBook, Moment, Proposer, Step};
    let c = book.c;
    let running = strategy_library::choice::choose(library, policy)
        .map_err(|_| "desk_decision_library_unavailable".to_owned())?
        .running
        .map(|running| running.run_id());
    let results = match running.as_deref() {
        Some(running) => crate::runtime::decision_journal::strategy_results(
            book.db,
            c,
            book.portfolio,
            Some(running),
            book.now,
        )
        .map_err(|_| "desk_decision_book_unavailable".to_owned())?,
        None => Vec::new(),
    };
    let rotation = RotationBook::read(
        c,
        policy,
        library,
        Moment {
            results,
            cutoff_ms: d.created_ms,
            now_ms: book.now,
            session_boundary: is_session_boundary(c, book.now),
            book_open: !(book.portfolio.halted || book.portfolio.stopped),
        },
    )
    .map_err(|_| "desk_decision_rotation_unavailable".to_owned())?;
    let choice = strategy_rotation::choose(
        &rotation,
        library,
        Proposer::Desk {
            turn_id: &d.turn_id,
            target: d.choice.as_deref(),
            reason: &d.rationale,
        },
    );
    if matches!(choice.proposal, Step::Rotate(_))
        && matches!(
            &choice.decision,
            Decision::Keep { .. } | Decision::StandDown { .. }
        )
    {
        record_selection(c, &choice.record)
            .map_err(|_| "desk_decision_record_failed".to_owned())?;
        return Err("desk_decision_comparison_held".to_owned());
    }
    Ok(choice.record)
}
