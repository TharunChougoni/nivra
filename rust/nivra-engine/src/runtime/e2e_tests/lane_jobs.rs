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
    // The pre-open cash turn may not choose for the swing sleeve.
    let select = json!([
        {"sleeve":"cash_swing","strategy_id":"none","reason":"another sleeve's call"},
        {"sleeve":"cash_intraday","strategy_id":"fallback:vwap_trend",
            "reason":"the reference strategy carries the sleeve"}
    ]);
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
    let calls = &turns[1]["tool_calls"];
    assert_eq!(calls[0]["error"], "desk_decision_wrong_sleeve", "{calls}");
    assert_eq!(calls[1]["ok"], true, "{calls}");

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
    // A pre-open answer left pending at the open is refused at the boundary.
    let mut store = store;
    let pending_at_open = store
        .post_decision(&NewDeskDecision {
            session: lanes.c.session,
            sleeve: SleeveId::CashIntraday.as_str(),
            slot: None,
            job_id: Some(job.id),
            turn_id: "late-pre-open",
            trigger: "choose_strategy",
            menu_sha256: None,
            choice: None,
            rationale: "stand down",
            expected_outcome: None,
            generation: decision.generation,
            incumbent: decision.choice.as_deref(),
            valid_until_ms: job.deadline_ms,
            now_ms: job.deadline_ms - 1,
        })
        .unwrap();
    assert_eq!(
        apply_all(&lanes, &mut db, &test_portfolio(), job.deadline_ms),
        1
    );
    let refused = store.decision(pending_at_open.id).unwrap().unwrap();
    assert_eq!(refused.state, DecisionState::Refused);
    assert_eq!(
        refused.refusal.as_deref(),
        Some("desk_decision_out_of_window")
    );
    assert!(!sleeve_writer::applied(&db, refused.id).unwrap());
    service.stop();
}

#[test]
fn e2e_lane_worker_and_coordinator_recover_a_running_job() {
    use crate::runtime::agent::service::LaneService;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let lanes = Lanes::new(SESSION, PRE_OPEN, 0);
    let panic_next = Arc::new(AtomicBool::new(false));
    let clock = {
        let panic_next = Arc::clone(&panic_next);
        let clock = Arc::clone(&lanes.clock);
        Arc::new(move || {
            if std::thread::current().name() == Some("nivra-agent-lanes") {
                assert!(
                    !panic_next.swap(false, Ordering::AcqRel),
                    "fake_coordinator_panicked"
                );
            }
            clock()
        })
    };
    let starts = Arc::new(AtomicUsize::new(0));
    let old_turn_stopped = Arc::new(AtomicBool::new(false));
    let script = Script::new([Act::PanicOnSpawn, Act::Hang, Act::Answer]);
    let spawner = {
        let starts = Arc::clone(&starts);
        let old_turn_stopped = Arc::clone(&old_turn_stopped);
        let journal = lanes.c.directory.join("model/agent/turns.ndjson");
        let spawn = script.spawner();
        Arc::new(move |kind| {
            if starts.fetch_add(1, Ordering::AcqRel) == 2 {
                old_turn_stopped.store(
                    std::fs::read_to_string(&journal)
                        .is_ok_and(|text| text.contains("agent_preempted")),
                    Ordering::Release,
                );
            }
            spawn(kind)
        })
    };
    let mut service = LaneService::start_with(&lanes.c, &lanes.cfg, spawner, clock).unwrap();
    assert!(lanes.drive(
        &mut service,
        |_| script.remaining() == 1,
        Duration::from_secs(10),
    ));

    assert!(lanes.diagnostics().contains("agent_worker_restarted"));
    assert_eq!(service.status()["workers"]["desk"]["restarts"], 1);
    panic_next.store(true, Ordering::Release);
    assert!(lanes.drive(&mut service, pre_open_done, Duration::from_secs(15)));
    service.stop();
    assert!(
        old_turn_stopped.load(Ordering::Acquire),
        "the job was replayed before its old turn stopped"
    );
    assert!(lanes.diagnostics().contains("agent_coordinator_restarted"));
    let jobs = lanes.jobs();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].attempts, 2);
}

#[test]
fn e2e_provider_breaker_parks_desk_and_review_retries_on_fallback_then_stops_idle() {
    use crate::runtime::agent::ModelSpec;

    let mut lanes = Lanes::new(SESSION, PRE_OPEN, 0).with_lane(Lane::Review);
    let agent = lanes.cfg.agent.as_mut().unwrap();
    agent.background_idle_ms = 10_000;
    agent.lanes.get_mut(&Lane::Review).unwrap().fallback = Some(ModelSpec {
        provider: "backup".into(),
        id: "alternate".into(),
        thinking: None,
    });
    let settings = agent.triggers();
    let script = Script::new([Act::Quota, Act::Exit, Act::Answer]);
    let mut service = lanes.start(&script);
    assert!(lanes.drive(
        &mut service,
        |l| {
            l.jobs()
                .iter()
                .any(|job| job.reason.as_deref() == Some("lane_provider_parked"))
        },
        Duration::from_secs(10),
    ));
    let now = (lanes.clock)();
    let mut store = lanes.store();
    let seal = Trigger::new(TriggerKind::Seal, "session_sealed", now - 1000);
    let oldest = jobs::enqueue(&mut store, &lanes.c, &settings, &seal, now).unwrap();
    let seal = Trigger::new(TriggerKind::Seal, "session_sealed", now);
    let recent = jobs::enqueue(&mut store, &lanes.c, &settings, &seal, now).unwrap();
    assert_eq!(oldest.id, recent.id);
    assert!(recent.deadline_ms > oldest.deadline_ms);
    assert_eq!(jobs::trigger(&recent).unwrap().observed_ms, now);

    assert!(lanes.drive(
        &mut service,
        |_| script.shutdowns() == 1,
        Duration::from_secs(20),
    ));
    let desk = lanes
        .jobs()
        .into_iter()
        .find(|job| job.kind == "pre_open")
        .unwrap();
    assert_eq!((desk.state, desk.attempts), (JobState::Queued, 0));
    assert!(desk.not_before_ms > (lanes.clock)());
    let review = store.job(recent.id).unwrap().unwrap();
    assert_eq!((review.state, review.attempts), (JobState::Done, 2));
    let turns = lanes.turns();
    assert_eq!(turns.len(), 3, "{turns:?}");
    assert_eq!(turns[0]["provider"], "fake");
    assert_eq!(turns[1]["status"], "error");
    assert_eq!(turns[1]["error"], "agent_exited");
    assert_eq!(turns[2]["status"], "ok");
    for turn in &turns[1..] {
        assert_eq!(turn["lane"], "review");
        assert_eq!(turn["provider"], "backup");
        assert_eq!(turn["model"], "alternate");
    }
    service.stop();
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
    let script = [Act::Exit, Act::Answer, Act::Exit, Act::Exit, Act::Exit];
    let mut service = lanes.start(&Script::new(script));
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

    // A request that crashes the agent on every attempt fails with its job:
    // one alert, and no later job answers it or runs empty.
    let question = MessageBody::ResearchRequest {
        question: "Why did the swing sleeve skip its entry?".into(),
        refs: Vec::new(),
    };
    let crashing = lane_queue::post(
        &mut db,
        SESSION,
        "ask-2",
        &question,
        (lanes.clock)(),
        3_600_000,
        4,
    )
    .unwrap();
    let requests = |l: &Lanes| -> Vec<_> {
        l.jobs()
            .into_iter()
            .filter(|job| job.kind == "request")
            .collect()
    };
    assert!(
        lanes.drive(
            &mut service,
            |l| requests(l).iter().any(|job| job.state == JobState::Failed),
            Duration::from_secs(30),
        ),
        "{:?}",
        lanes.jobs()
    );
    let request = lane_queue::load(&db, &crashing.message.id)
        .unwrap()
        .unwrap();
    assert_eq!(request.state, MessageState::Failed);
    assert_eq!(
        request.reason,
        Some(lane_queue::TransitionReason::AttemptsExhausted)
    );
    // Long enough for the coordinator to count the queued requests again.
    lanes.drive(&mut service, |_| false, Duration::from_secs(6));
    service.stop();
    let jobs = requests(&lanes);
    assert_eq!(jobs.len(), 2, "{jobs:?}");
    assert_eq!(jobs[1].attempts, jobs::MAX_ATTEMPTS);
    assert_eq!(lanes.diagnostics().matches("lane_job_lost").count(), 1);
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
fn e2e_desk_loss_steps_survive_restart_and_deadline_keeps_fallback() {
    use crate::runtime::agent::triggers::{Observation, Phase, TriggerEngine};
    use nivra_core::book::SlotSchedule;
    let lanes = Lanes::new(SESSION, 10 * 60, 0);
    let settings = lanes.cfg.agent.as_ref().unwrap().triggers();
    let now = (lanes.clock)();
    let mut engine = TriggerEngine::new(settings.clone());
    let mut obs = Observation {
        now,
        minute: 600,
        phase: Phase::Open,
        options: Some(SlotSchedule::NSE),
        swing: true,
        loss_bps: 99,
        strategy_supervision: true,
        requests_queued: 0,
        after_close_due: false,
        review_running: false,
        open: &Default::default(),
    };
    let pre_open = engine.observe(&Observation {
        phase: Phase::PreOpen,
        minute: PRE_OPEN,
        ..obs
    });
    assert_eq!(
        pre_open
            .iter()
            .map(|t| t.reason.as_str())
            .collect::<Vec<_>>(),
        ["choose_swing", "choose_strategy", "choose_options"]
    );
    // The swing choice closes a minute before the open, while today's plan
    // can still take it; the pre-open options choice covers the open slot.
    let session_ms = nivra_core::time::ist_midnight_ms(lanes.c.session);
    assert_eq!(
        jobs::deadline(&lanes.c, &settings, &pre_open[0]),
        session_ms + i64::from(OPEN - 1) * 60_000
    );
    assert!(
        engine
            .observe(&Observation {
                minute: 9 * 60 + 20,
                ..obs
            })
            .is_empty()
    );
    assert!(engine.observe(&obs).is_empty());
    obs.loss_bps = 100;
    let triggers = engine.observe(&obs);
    assert_eq!(triggers.len(), 1);
    let mut store = lanes.store();
    let job = jobs::enqueue(&mut store, &lanes.c, &settings, &triggers[0], now).unwrap();
    let mut restarted = TriggerEngine::new(settings.clone());
    restarted.restore(&[jobs::trigger(&job).unwrap()]);
    assert!(restarted.observe(&obs).is_empty());
    obs.loss_bps = 210;
    assert_eq!(restarted.observe(&obs).len(), 1);
    // A loss that crosses both steps in one pass asks the desk once, at the
    // higher step, and the lower step stays spent after a restart.
    let jump = Observation {
        loss_bps: 250,
        ..obs
    };
    let once = TriggerEngine::new(settings.clone()).observe(&jump);
    assert_eq!(
        once.iter().map(|t| t.score).collect::<Vec<_>>(),
        [Some(200.0)]
    );
    let mut after = TriggerEngine::new(settings.clone());
    after.restore(&once);
    assert!(after.observe(&jump).is_empty());
    obs.minute = 645;
    assert_eq!(restarted.observe(&obs)[0].reason, "midday");
    assert!(restarted.observe(&obs).is_empty());
    let expire = |lanes: &Lanes, store: &mut nivra_store::research_memory::Store, deadline: i64| {
        store.expire_jobs(deadline + 1).unwrap();
        let mut service = lanes.start(&Script::new([]));
        service.offer(LaneSnapshot {
            now: deadline + 1,
            minute: 615,
            ..lanes.snapshot()
        });
        for _ in 0..50 {
            if !store.pending_decisions().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        service.stop();
        let mut decisions = store.pending_decisions().unwrap();
        assert_eq!(decisions.len(), 1);
        let decision = decisions.pop().unwrap();
        assert_eq!(decision.trigger, "host_deadline");
        decision
    };
    let kept = expire(&lanes, &mut store, job.deadline_ms);
    assert_eq!(kept.choice.as_deref(), Some("fallback:vwap_trend"));
    assert_eq!(kept.rationale, "deadline_keep");

    for fallback in [true, false] {
        let mut lanes = Lanes::new(SESSION, 600, 0);
        if !fallback {
            lanes
                .cfg
                .strategy_execution
                .as_mut()
                .unwrap()
                .fallback
                .clear();
        }
        let policy = lanes.cfg.strategy_policy().unwrap();
        let library = crate::runtime::strategy_library::Library::at(
            crate::runtime::strategy_library::root(&lanes.c).unwrap(),
        );
        library
            .select_by_lane(None, &policy, "no incumbent", None, now)
            .unwrap();
        let mut store = lanes.store();
        let job = jobs::enqueue(
            &mut store,
            &lanes.c,
            &lanes.cfg.agent.as_ref().unwrap().triggers(),
            &triggers[0],
            now,
        )
        .unwrap();
        let default = expire(&lanes, &mut store, job.deadline_ms);
        if fallback {
            assert_eq!(default.rationale, "deadline_fallback");
            assert_eq!(default.choice.as_deref(), Some("fallback:vwap_trend"));
        } else {
            assert_eq!(default.rationale, "deadline_stand_down");
            assert!(default.choice.is_none());
        }
    }
}

/// A failing strategy hands its sleeve to the next fallback through the
/// mailbox, cash and options alike. A refused handover is posted again on a
/// later pass, and a risk latch lets it through because it only lowers risk.
#[test]
fn e2e_host_failing_fallback_is_posted_again_after_a_refusal() {
    use crate::runtime::agent::service::LaneService;
    use crate::runtime::wide::strategy_run::StrategyHealth;
    use nivra_core::book::{RiskScope, SessionSlot, SlotSchedule, SlotWindow};
    use nivra_core::finance::Amount;
    use nivra_core::risk::{RiskLatch, RiskReason, RiskState};
    use nivra_store::research_memory::DeskDecision;
    let mut lanes = Lanes::new(SESSION, 10 * 60, 0);
    lanes.c.nifty_options.enabled = true;
    // The afternoon slot takes entries for ten minutes, less than a desk
    // job's life, so its job ends at the slot's boundary.
    let mut windows = *SlotSchedule::NSE.windows();
    windows[2] = SlotWindow {
        entry_until: 13 * 60 + 25,
        ..windows[2]
    };
    lanes.c.sleeves.options.slot_schedule = SlotSchedule::new(windows).unwrap();
    let exec = lanes.cfg.strategy_execution.as_mut().unwrap();
    exec.fallback.push("bollinger_reversion".into());
    exec.options_fallback = vec![
        "nifty_option_orb_vwap".into(),
        "nifty_option_momentum_pullback".into(),
    ];
    let failing = |id: &str| {
        Some(StrategyHealth {
            active_strategy_id: Some(id.into()),
            blocked_reason: Some("strategy_exit"),
            ..Default::default()
        })
    };
    let mut service = lanes.start(&Script::new([]));
    let posted = |service: &mut LaneService, ahead_ms: i64, count: usize| -> Vec<DeskDecision> {
        for _ in 0..60 {
            service.offer(LaneSnapshot {
                now: (lanes.clock)() + ahead_ms,
                decision_ready: true,
                strategy_health: failing("fallback:vwap_trend"),
                options_health: failing("fallback:nifty_option_orb_vwap"),
                ..lanes.snapshot()
            });
            let pending = lanes.store().pending_decisions().unwrap();
            if pending.len() >= count {
                return pending;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("no host decision posted");
    };
    let shape = |d: &DeskDecision| {
        (
            d.sleeve.clone(),
            d.slot.clone(),
            d.trigger.clone(),
            d.choice.clone(),
            d.rationale.clone(),
        )
    };
    let handover = [
        (
            "cash_intraday".to_owned(),
            None,
            "host_failing".to_owned(),
            Some("fallback:bollinger_reversion".to_owned()),
            "failing".to_owned(),
        ),
        (
            "options".to_owned(),
            Some("open".to_owned()),
            "host_failing".to_owned(),
            Some("fallback:nifty_option_momentum_pullback".to_owned()),
            "failing".to_owned(),
        ),
    ];
    let first = posted(&mut service, 0, 2);
    assert_eq!(first.iter().map(shape).collect::<Vec<_>>(), handover);

    // The book refuses both: the window passed before the controller got to them.
    let mut db = rusqlite::Connection::open(lanes.c.directory.join("paper.sqlite")).unwrap();
    let apply =
        |db: &mut rusqlite::Connection, portfolio: &nivra_core::execution::Portfolio, now| {
            mailbox::apply_pending(
                &mut lanes.store(),
                &mut Book {
                    c: &lanes.c,
                    cfg: &lanes.cfg,
                    db,
                    portfolio,
                    now,
                },
            )
            .unwrap()
        };
    assert_eq!(
        apply(&mut db, &test_portfolio(), first[0].valid_until_ms),
        2
    );
    for d in &first {
        let settled = lanes.store().decision(d.id).unwrap().unwrap();
        assert_eq!(
            settled.refusal.as_deref(),
            Some("desk_decision_out_of_window")
        );
    }

    // A pass a minute after the refusal posts the handover again, and it
    // applies under a risk latch that holds the whole book.
    let ahead = first[0].valid_until_ms - (lanes.clock)() + 61_000;
    let again = posted(&mut service, ahead, 2);
    assert_eq!(again.iter().map(shape).collect::<Vec<_>>(), handover);
    let mut latched = test_portfolio();
    let mut risk = RiskState::new(
        nivra_core::time::ExchangeDate::from_date(lanes.c.session).unwrap(),
        &latched.allocations,
    )
    .unwrap();
    risk.latches.push(RiskLatch {
        scope: RiskScope::Book,
        reason: RiskReason::DailyLoss,
        at_ms: (lanes.clock)(),
        loss: Amount::from_integer(5_000),
        limit: Amount::from_integer(1_000),
    });
    latched.risk = Some(risk);
    let now = (lanes.clock)() + ahead;
    assert_eq!(apply(&mut db, &latched, now), 2);
    let library = crate::runtime::strategy_library::Library::at(
        crate::runtime::strategy_library::root(&lanes.c).unwrap(),
    );
    for (d, (sleeve, slot)) in again.iter().zip([
        (SleeveId::CashIntraday, None),
        (SleeveId::Options, Some(SessionSlot::Open)),
    ]) {
        let settled = lanes.store().decision(d.id).unwrap().unwrap();
        assert_eq!(settled.state, DecisionState::Applied, "{settled:?}");
        let policy = lanes.cfg.sleeve_policy(sleeve).unwrap().with_slot(slot);
        let running = crate::runtime::strategy_library::choice::choose(&library, &policy)
            .unwrap()
            .running
            .map(|r| r.run_id());
        assert_eq!(running, d.choice);
    }

    // The desk's own choices stop at a passed window, the sleeve their
    // trigger names, the latch and a writer that moved since the desk read
    // it (the cash executor took the handover); a fresh one applies, once.
    // No basis is saved for the host's decisions.
    sleeve_writer::assign(
        &db,
        SleeveId::CashIntraday,
        None,
        Some("fallback:bollinger_reversion"),
    )
    .unwrap()
    .unwrap();
    let generation = sleeve_writer::generation(&db, SleeveId::CashIntraday).unwrap();
    let mut store = lanes.store();
    let mut desk = |trigger, generation, valid_until_ms| {
        store
            .post_decision(&NewDeskDecision {
                session: lanes.c.session,
                sleeve: SleeveId::CashIntraday.as_str(),
                slot: None,
                job_id: None,
                turn_id: "desk-1",
                trigger,
                menu_sha256: None,
                choice: Some("fallback:vwap_trend"),
                rationale: "the reference strategy carries the sleeve",
                expected_outcome: None,
                generation,
                incumbent: Some("fallback:bollinger_reversion"),
                valid_until_ms,
                now_ms: now,
            })
            .unwrap()
            .id
    };
    let late = desk("losing", generation, now - 1);
    let wrong = desk("choose_swing", generation, now + 60_000);
    let latched_choice = desk("losing", generation, now + 60_000);
    latched.risk.as_mut().unwrap().latches[0].scope = RiskScope::Sleeve(SleeveId::CashIntraday);
    assert_eq!(apply(&mut db, &latched, now), 3);
    let stale = desk("losing", generation - 1, now + 60_000);
    let fresh = desk("losing", generation, now + 60_000);
    assert_eq!(apply(&mut db, &test_portfolio(), now), 2);
    let mut store = lanes.store();
    let refusal = |id| store.decision(id).unwrap().unwrap().refusal;
    for (id, code) in [
        (late, "desk_decision_out_of_window"),
        (wrong, "desk_decision_wrong_sleeve"),
        (latched_choice, "desk_decision_risk_latched"),
        (stale, "desk_decision_stale_generation"),
    ] {
        assert_eq!(refusal(id).as_deref(), Some(code));
        assert!(!sleeve_writer::applied(&db, id).unwrap());
    }
    let settled = store.decision(fresh).unwrap().unwrap();
    assert_eq!(settled.state, DecisionState::Applied, "{settled:?}");
    assert!(sleeve_writer::applied(&db, fresh).unwrap());
    assert!(store.desk_basis(fresh).unwrap().is_some());
    assert!(
        again
            .iter()
            .all(|d| store.desk_basis(d.id).unwrap().is_none())
    );
    assert_eq!(apply(&mut db, &test_portfolio(), now), 0);

    // An options slot job ends at the slot's boundary, and the host keeps
    // that slot's running version when the desk did not choose.
    let settings = lanes.cfg.agent.as_ref().unwrap().triggers();
    let afternoon = Trigger::new(TriggerKind::Schedule, "afternoon", now);
    let job = jobs::enqueue(&mut store, &lanes.c, &settings, &afternoon, now).unwrap();
    assert_eq!(
        job.deadline_ms,
        nivra_core::time::ist_midnight_ms(lanes.c.session) + (13 * 60 + 25) * 60_000
    );
    store.expire_jobs(job.deadline_ms + 1).unwrap();
    let mut kept = None;
    for _ in 0..60 {
        service.offer(LaneSnapshot {
            now: job.deadline_ms + 1,
            minute: 13 * 60 + 25,
            ..lanes.snapshot()
        });
        kept = lanes.store().pending_decisions().unwrap().pop();
        if kept.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    service.stop();
    let kept = kept.expect("no deadline decision for the afternoon slot");
    assert_eq!(
        (
            kept.trigger.as_str(),
            kept.slot.as_deref(),
            kept.choice.as_deref()
        ),
        (
            "host_deadline",
            Some("afternoon"),
            Some("fallback:nifty_option_orb_vwap")
        )
    );
    assert_eq!(kept.rationale, "deadline_keep");
}

/// Apply every pending decision to the paper book at `now`.
fn apply_all(
    lanes: &Lanes,
    db: &mut rusqlite::Connection,
    portfolio: &nivra_core::execution::Portfolio,
    now: i64,
) -> usize {
    mailbox::apply_pending(
        &mut lanes.store(),
        &mut Book {
            c: &lanes.c,
            cfg: &lanes.cfg,
            db,
            portfolio,
            now,
        },
    )
    .unwrap()
}

/// What the cash intraday sleeve runs now.
fn cash_running(lanes: &Lanes) -> Option<String> {
    let library = crate::runtime::strategy_library::Library::at(
        crate::runtime::strategy_library::root(&lanes.c).unwrap(),
    );
    let policy = lanes.cfg.sleeve_policy(SleeveId::CashIntraday).unwrap();
    crate::runtime::strategy_library::choice::choose(&library, &policy)
        .unwrap()
        .running
        .map(|r| r.run_id())
}

/// A decision made against one incumbent never applies after the sleeve
/// moved to another, even when the executor has not taken the move yet and
/// the writer generation still matches (`DeskMailbox.tla`, Supersede). A
/// decision the book recorded before the controller died still reaches the
/// strategy library on the next pass (`DeskMailbox.tla`, Reconcile).
#[test]
fn e2e_mailbox_refuses_a_superseded_decision_and_heals_an_interrupted_apply() {
    let mut lanes = Lanes::new(SESSION, 10 * 60, 0);
    let exec = lanes.cfg.strategy_execution.as_mut().unwrap();
    exec.fallback.push("bollinger_reversion".into());
    let now = (lanes.clock)();
    let mut db = rusqlite::Connection::open(lanes.c.directory.join("paper.sqlite")).unwrap();
    sleeve_writer::ensure(&db).unwrap();
    let vwap = "fallback:vwap_trend";
    let bollinger = "fallback:bollinger_reversion";
    assert_eq!(cash_running(&lanes).as_deref(), Some(vwap));
    let post = |turn_id: &str, trigger: &str, incumbent: &str, choice: Option<&str>| {
        lanes
            .store()
            .post_decision(&NewDeskDecision {
                session: lanes.c.session,
                sleeve: SleeveId::CashIntraday.as_str(),
                slot: None,
                job_id: None,
                turn_id,
                trigger,
                menu_sha256: None,
                choice,
                rationale: "the fixture's choice",
                expected_outcome: None,
                generation: 0,
                incumbent: Some(incumbent),
                valid_until_ms: now + 60_000,
                now_ms: now,
            })
            .unwrap()
    };
    // The desk and the host both answer while vwap_trend runs: the desk
    // moves to bollinger_reversion, the host's failing handover stands the
    // sleeve down. Both read generation 0, and the executor takes nothing
    // between them, so the generation still matches when the second applies.
    let desk = post("desk-1", "losing", vwap, Some(bollinger));
    let host = post(
        "host-failing-0-fallback:vwap_trend",
        "host_failing",
        vwap,
        None,
    );
    assert_eq!(apply_all(&lanes, &mut db, &test_portfolio(), now), 2);
    let store = lanes.store();
    assert_eq!(
        store.decision(desk.id).unwrap().unwrap().state,
        DecisionState::Applied
    );
    let refused = store.decision(host.id).unwrap().unwrap();
    assert_eq!(
        (refused.state, refused.refusal.as_deref()),
        (DecisionState::Refused, Some("desk_decision_superseded")),
        "{refused:?}"
    );
    assert!(!sleeve_writer::applied(&db, host.id).unwrap());
    assert_eq!(cash_running(&lanes).as_deref(), Some(bollinger));

    // The controller recorded the next switch in the book and died before
    // the strategy library heard of it: the row is still pending.
    let back = post("desk-2", "losing", bollinger, Some(vwap));
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    assert_eq!(
        sleeve_writer::record_switch(
            &tx,
            &sleeve_writer::DeskSwitch {
                decision_id: back.id,
                sleeve: SleeveId::CashIntraday,
                slot: None,
                choice: Some(vwap),
                generation: 0,
                now_ms: now,
            },
        )
        .unwrap(),
        None
    );
    tx.commit().unwrap();
    assert_eq!(cash_running(&lanes).as_deref(), Some(bollinger));
    assert_eq!(apply_all(&lanes, &mut db, &test_portfolio(), now + 1), 1);
    assert_eq!(
        lanes.store().decision(back.id).unwrap().unwrap().state,
        DecisionState::Applied
    );
    assert_eq!(cash_running(&lanes).as_deref(), Some(vwap));
}

/// A failing strategy is replaced by a fallback that has not failed this
/// session, and the sleeve stands down once every fallback failed: the host
/// never hands the sleeve back to a fallback it already took it from
/// (`DeskMailbox.tla`, HostSkipsFailed). A failing strategy the desk put
/// back before the executor moved is answered again (RepostAfterApply).
#[test]
fn e2e_host_failing_never_returns_to_a_failed_fallback() {
    use crate::runtime::agent::service::LaneService;
    use crate::runtime::wide::strategy_run::StrategyHealth;
    use nivra_store::research_memory::DeskDecision;
    let mut lanes = Lanes::new(SESSION, 10 * 60, 0);
    let exec = lanes.cfg.strategy_execution.as_mut().unwrap();
    exec.fallback.push("bollinger_reversion".into());
    let vwap = "fallback:vwap_trend";
    let bollinger = "fallback:bollinger_reversion";
    let mut db = rusqlite::Connection::open(lanes.c.directory.join("paper.sqlite")).unwrap();
    sleeve_writer::ensure(&db).unwrap();
    let mut service = lanes.start(&Script::new([]));
    let mut ahead = 0;
    // Offer snapshots in which `failing` runs and fails until the host posts
    // a new handover; it comes back as the newest pending decision.
    let mut handover = |service: &mut LaneService, failing: &str| -> DeskDecision {
        for _ in 0..60 {
            ahead += 1_100;
            service.offer(LaneSnapshot {
                now: (lanes.clock)() + ahead,
                decision_ready: true,
                strategy_health: Some(StrategyHealth {
                    active_strategy_id: Some(failing.into()),
                    blocked_reason: Some("strategy_exit"),
                    ..Default::default()
                }),
                ..lanes.snapshot()
            });
            if let Some(d) = lanes.store().pending_decisions().unwrap().pop() {
                return d;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("no failing handover posted for {failing}");
    };
    let now = (lanes.clock)();
    let first = handover(&mut service, vwap);
    assert_eq!(first.choice.as_deref(), Some(bollinger));
    assert_eq!(apply_all(&lanes, &mut db, &test_portfolio(), now), 1);
    assert_eq!(cash_running(&lanes).as_deref(), Some(bollinger));

    // Before the executor takes the handover, the desk puts vwap_trend back.
    let desk = lanes
        .store()
        .post_decision(&NewDeskDecision {
            session: lanes.c.session,
            sleeve: SleeveId::CashIntraday.as_str(),
            slot: None,
            job_id: None,
            turn_id: "desk-1",
            trigger: "losing",
            menu_sha256: None,
            choice: Some(vwap),
            rationale: "the desk prefers the trend",
            expected_outcome: None,
            generation: 0,
            incumbent: Some(bollinger),
            valid_until_ms: now + 60_000,
            now_ms: now,
        })
        .unwrap();
    assert_eq!(apply_all(&lanes, &mut db, &test_portfolio(), now), 1);
    assert_eq!(
        lanes.store().decision(desk.id).unwrap().unwrap().state,
        DecisionState::Applied
    );
    assert_eq!(cash_running(&lanes).as_deref(), Some(vwap));
    // vwap_trend fails again at the same generation: the host answers again.
    let again = handover(&mut service, vwap);
    assert_eq!(again.choice.as_deref(), Some(bollinger));
    assert_eq!(apply_all(&lanes, &mut db, &test_portfolio(), now), 1);

    // The executor takes bollinger_reversion, and it fails too. Every
    // fallback has failed today: the sleeve stands down.
    sleeve_writer::assign(&db, SleeveId::CashIntraday, None, Some(bollinger))
        .unwrap()
        .unwrap();
    let last = handover(&mut service, bollinger);
    service.stop();
    assert_eq!(
        (last.choice.as_deref(), last.rationale.as_str()),
        (None, "failing")
    );
}

#[test]
fn e2e_research_loop_step_runs_without_reading_live_session_context() {
    let mut lanes = Lanes::new(SESSION, 4 * 60 + 28, 0).with_lane(Lane::Research);
    lanes.cfg.autoresearch = Some(crate::runtime::autoresearch::AutoresearchSettings {
        enabled: true,
        ..Default::default()
    });
    // Removing the book proves a research-loop step never opens paper.sqlite
    // or runs call_time_input / latest_daily_bars before calling autoresearch::step.
    std::fs::remove_file(lanes.c.directory.join("paper.sqlite")).unwrap();
    let script = Script::new([]);
    let mut service = lanes.start(&script);
    let recorded = lanes.drive(
        &mut service,
        |l| l.store().loop_state().unwrap().is_some(),
        Duration::from_secs(5),
    );
    service.stop();
    assert!(recorded, "research_loop step never wrote loop_state");
}

#[test]
fn e2e_transient_unprepared_pre_open_does_not_expire_desk_job() {
    let lanes = Lanes::new(SESSION, PRE_OPEN, 0);
    let mut service = lanes.start(&Script::new([Act::Select(serde_json::json!({
        "strategy_id": "fallback:vwap_trend",
        "reason": "pre-open choice",
    }))]));
    // Enqueue a pre_open desk job directly as if choose_options waited behind
    // an earlier pre_open turn.
    let now = (lanes.clock)();
    let trigger = crate::runtime::agent::triggers::Trigger::new(
        crate::runtime::agent::triggers::TriggerKind::PreOpen,
        "choose_strategy",
        now,
    );
    let settings = lanes.cfg.agent.as_ref().unwrap().triggers();
    jobs::enqueue(&mut lanes.store(), &lanes.c, &settings, &trigger, now).unwrap();

    // Offer transiently unprepared snapshots during PreOpen (before 09:15):
    // the desk job must stay queued rather than expiring as agent_book_not_trading.
    for _ in 0..10 {
        service.offer(LaneSnapshot {
            prepared: false,
            ..lanes.snapshot()
        });
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        lanes
            .jobs()
            .iter()
            .all(|job| job.state != JobState::Expired),
        "transient unprepared snapshot expired pre_open job: {:?}",
        lanes.jobs()
    );

    // Once prepared recovers, the desk job runs and finishes cleanly.
    assert!(
        lanes.drive(&mut service, pre_open_done, Duration::from_secs(10)),
        "pre_open job did not run after prepared recovered: {:?}",
        lanes.jobs()
    );
    service.stop();
}
