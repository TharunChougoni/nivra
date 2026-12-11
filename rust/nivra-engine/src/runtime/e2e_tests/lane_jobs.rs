//! Durable lane jobs and the desk mailbox, end to end: a scripted pi agent
//! behind the real lane service, the research record and a paper book.
use super::fake_pi::{Act, Lanes, Script};
use super::*;
use crate::runtime::agent::Lane;
use crate::runtime::agent::jobs;
use crate::runtime::agent::mailbox::{self, Book};
use crate::runtime::agent::service::LaneSnapshot;
use crate::runtime::agent::triggers::{Trigger, TriggerKind};
use crate::runtime::lane_queue::{self, MessageBody, MessageState};
use nivra_core::book::SleeveId;
use nivra_store::research_memory::{DecisionState, JobState, NewDeskDecision};
use nivra_store::sleeve_writer;
use serde_json::json;
use std::time::Duration;

const SESSION: &str = "2026-12-11";
/// 09:05, inside the pre-open window and ten minutes before the open.
const PRE_OPEN: u32 = 9 * 60 + 5;
const OPEN: u32 = 9 * 60 + 15;

fn pre_open_done(lanes: &Lanes) -> bool {
    lanes
        .jobs()
        .iter()
        .any(|job| job.kind == "pre_open" && job.state == JobState::Done)
}

#[test]
fn e2e_desk_job_runs_again_after_its_agent_crashes_and_its_choice_reaches_the_book() {
    let lanes = Lanes::new(SESSION, PRE_OPEN, 0);
    let select = json!({"sleeve":"cash_intraday","strategy_id":"fallback:vwap_trend",
        "reason":"the reference strategy carries the sleeve"});
    let script = Script::new([Act::Exit, Act::Select(select)]);
    let mut service = lanes.start(&script);
    assert!(
        lanes.drive(&mut service, pre_open_done, Duration::from_secs(20)),
        "{:?}",
        lanes.jobs()
    );
    let job = lanes
        .jobs()
        .into_iter()
        .find(|j| j.kind == "pre_open")
        .unwrap();
    assert_eq!(job.attempts, 2);
    let turns = lanes.turns();
    assert_eq!(turns[0]["status"], "error");
    assert_eq!(turns[0]["error"], "agent_exited");
    assert_eq!(turns[1]["status"], "ok");
    assert_eq!(turns[1]["selection"]["status"], "pending");

    // The choice waits in the mailbox; the controller applies it.
    let store = lanes.store();
    let pending = store.pending_decisions().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].job_id, Some(job.id));
    assert_eq!(pending[0].valid_until_ms, job.deadline_ms);
    let mut db = open_book(&lanes.c).unwrap();
    service
        .apply_mailbox(&mut Book {
            c: &lanes.c,
            cfg: &lanes.cfg,
            db: &mut db,
            portfolio: &test_portfolio(),
            now: (lanes.clock)(),
        })
        .unwrap();
    let decision = store.decision(pending[0].id).unwrap().unwrap();
    assert_eq!(decision.state, DecisionState::Applied, "{decision:?}");
    assert!(sleeve_writer::applied(&db, decision.id).unwrap());
    service.stop();
}

#[test]
fn e2e_lane_worker_restarts_after_its_thread_dies() {
    let lanes = Lanes::new(SESSION, PRE_OPEN, 0);
    let script = Script::new([Act::PanicOnSpawn, Act::Answer]);
    let mut service = lanes.start(&script);
    assert!(
        lanes.drive(&mut service, pre_open_done, Duration::from_secs(20)),
        "{:?}",
        lanes.jobs()
    );
    assert!(lanes.diagnostics().contains("agent_worker_restarted"));
    let job = lanes
        .jobs()
        .into_iter()
        .find(|j| j.kind == "pre_open")
        .unwrap();
    assert_eq!(job.attempts, 2);
    assert_eq!(service.status()["workers"]["desk"]["restarts"], 1);
    service.stop();
}

#[test]
fn e2e_review_cut_off_by_a_crash_runs_on_its_next_attempt() {
    let lanes = Lanes::new(SESSION, 10 * 60, 0).with_lane(Lane::Review);
    let now = (lanes.clock)();
    let seal = Trigger::new(TriggerKind::Seal, "session_sealed", now);
    let settings = lanes.cfg.agent.as_ref().unwrap().triggers();
    jobs::enqueue(&mut lanes.store(), &lanes.c, &settings, &seal, now).unwrap();
    let mut service = lanes.start(&Script::new([Act::Exit, Act::Answer]));
    assert!(
        lanes.drive(
            &mut service,
            |l| l.jobs()[0].state == JobState::Done,
            Duration::from_secs(20),
        ),
        "{:?}",
        lanes.jobs()
    );
    service.stop();
    // The first attempt claimed the session's review; its retry still ran.
    assert_eq!(lanes.jobs()[0].attempts, 2);
    let reviews: Vec<_> = lanes
        .turns()
        .into_iter()
        .filter(|turn| turn["lane"] == "review")
        .map(|turn| turn["status"].clone())
        .collect();
    assert_eq!(reviews, [json!("error"), json!("ok")]);
}

#[test]
fn e2e_controller_restart_resumes_a_running_desk_job() {
    let lanes = Lanes::new(SESSION, PRE_OPEN, 0);
    let mut service = lanes.start(&Script::new([Act::Hang]));
    assert!(lanes.drive(
        &mut service,
        |l| l.jobs().iter().any(|job| job.state == JobState::Running),
        Duration::from_secs(10),
    ));
    service.stop();
    // A stop leaves the job running; nothing settles it as lost.
    let jobs = lanes.jobs();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].state, JobState::Running);

    let mut restarted = lanes.start(&Script::new([Act::Answer]));
    assert!(
        lanes.drive(&mut restarted, pre_open_done, Duration::from_secs(20)),
        "{:?}",
        lanes.jobs()
    );
    // The pre-open trigger did not fire again: the resumed job carried it,
    // and the restart did not spend an attempt.
    let jobs = lanes.jobs();
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    assert_eq!(jobs[0].attempts, 1);
    restarted.stop();
}

#[test]
fn e2e_research_request_cut_off_by_a_crash_is_answered_on_the_next_attempt() {
    let lanes = Lanes::new(SESSION, 10 * 60, 0).with_lane(Lane::Research);
    let mut db = lanes.store().into_connection();
    let question = MessageBody::ResearchRequest {
        question: "Why did the opening strategy stand down?".into(),
        refs: Vec::new(),
    };
    let posted = lane_queue::post(
        &mut db,
        SESSION,
        "ask-1",
        &question,
        (lanes.clock)(),
        3_600_000,
        4,
    )
    .unwrap();
    let mut service = lanes.start(&Script::new([Act::Exit, Act::Answer]));
    assert!(
        lanes.drive(
            &mut service,
            |l| l
                .jobs()
                .iter()
                .any(|job| job.kind == "request" && job.state == JobState::Done),
            Duration::from_secs(20),
        ),
        "{:?}",
        lanes.jobs()
    );
    // The crash put the request back in the queue instead of failing it.
    let request = lane_queue::load(&db, &posted.message.id).unwrap().unwrap();
    assert_eq!(request.state, MessageState::Done);
    let job = lanes
        .jobs()
        .into_iter()
        .find(|j| j.kind == "request")
        .unwrap();
    assert_eq!(job.attempts, 2);
    service.stop();
}

/// Hold `research.sqlite`'s write lock, as a long write by another process
/// does.
fn hold_research_record(lanes: &Lanes) -> rusqlite::Connection {
    let db = lanes.store().into_connection();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    db
}

#[test]
fn e2e_lane_jobs_survive_a_busy_research_record() {
    // Six seconds before the open: the pre-open choice must be made by then.
    let lanes = Lanes::new(SESSION, OPEN, -6_000);
    let mut service = lanes.start(&Script::new([Act::Hang]));
    // History is not prepared yet: nothing fires, the record opens.
    for _ in 0..10 {
        service.offer(LaneSnapshot {
            prepared: false,
            ..lanes.snapshot()
        });
        std::thread::sleep(Duration::from_millis(50));
    }
    // The pre-open trigger fires while another writer holds the record.
    let busy = hold_research_record(&lanes);
    service.offer(lanes.snapshot());
    std::thread::sleep(Duration::from_millis(3_000));
    drop(busy);
    assert!(
        lanes.drive(
            &mut service,
            |l| l.jobs().iter().any(|job| job.state == JobState::Running),
            Duration::from_secs(2),
        ),
        "the pre-open trigger was never journalled: {:?}",
        lanes.jobs()
    );
    // The turn hangs until the deadline aborts it, and the record is busy
    // again when the attempt settles.
    let deadline = lanes.jobs()[0].deadline_ms;
    let busy = hold_research_record(&lanes);
    let settled_ms = deadline + 3_000 - (lanes.clock)();
    std::thread::sleep(Duration::from_millis(settled_ms.max(0) as u64));
    drop(busy);
    assert!(
        lanes.drive(
            &mut service,
            |l| l.jobs()[0].alerted_ms.is_some(),
            Duration::from_secs(10),
        ),
        "{:?}",
        lanes.jobs()
    );
    let job = lanes.jobs().into_iter().next().unwrap();
    assert_eq!(job.kind, "pre_open");
    assert_eq!(job.state, JobState::Expired);
    assert_eq!(job.reason.as_deref(), Some("lane_job_deadline_passed"));
    assert!(lanes.diagnostics().contains("lane_job_lost"));
    // The turn was aborted at the deadline, not left running.
    assert_eq!(lanes.turns()[0]["error"], "agent_turn_timeout");
    service.stop();
}

#[test]
fn e2e_desk_mailbox_refuses_stale_and_late_decisions() {
    let lanes = Lanes::new(SESSION, 10 * 60, 0);
    let mut db = open_book(&lanes.c).unwrap();
    // The cash executor switched once since the desk read the book.
    sleeve_writer::assign(
        &db,
        SleeveId::CashIntraday,
        None,
        Some("fallback:vwap_trend"),
    )
    .unwrap()
    .unwrap();
    let now = (lanes.clock)();
    let mut store = lanes.store();
    let mut post = |generation, valid_until_ms| {
        store
            .post_decision(&NewDeskDecision {
                session: lanes.c.session,
                sleeve: SleeveId::CashIntraday.as_str(),
                slot: None,
                job_id: None,
                turn_id: "desk-1",
                trigger: "strategy_health",
                menu_sha256: None,
                choice: Some("fallback:vwap_trend"),
                rationale: "the reference strategy carries the sleeve",
                expected_outcome: None,
                generation,
                valid_until_ms,
                now_ms: now,
            })
            .unwrap()
            .id
    };
    let stale = post(0, now + 60_000);
    let late = post(1, now - 1);
    let fresh = post(1, now + 60_000);
    let mut book = Book {
        c: &lanes.c,
        cfg: &lanes.cfg,
        db: &mut db,
        portfolio: &test_portfolio(),
        now,
    };
    assert_eq!(mailbox::apply_pending(&mut store, &mut book).unwrap(), 3);
    let store = lanes.store();
    let settled = |id| store.decision(id).unwrap().unwrap();
    assert_eq!(
        settled(stale).refusal.as_deref(),
        Some("desk_decision_stale_generation")
    );
    assert_eq!(
        settled(late).refusal.as_deref(),
        Some("desk_decision_out_of_window")
    );
    assert_eq!(
        settled(fresh).state,
        DecisionState::Applied,
        "{:?}",
        settled(fresh)
    );
    // Only the applied decision is in the book, and a second pass finds
    // nothing left to do.
    assert!(sleeve_writer::applied(&db, fresh).unwrap());
    assert!(!sleeve_writer::applied(&db, stale).unwrap());
    let mut book = Book {
        c: &lanes.c,
        cfg: &lanes.cfg,
        db: &mut db,
        portfolio: &test_portfolio(),
        now,
    };
    assert_eq!(
        mailbox::apply_pending(&mut lanes.store(), &mut book).unwrap(),
        0
    );
}
