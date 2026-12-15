use super::*;
use crate::runtime::{
    agent::{Lane, jobs, playbooks},
    autoresearch,
    lane_queue::{self, MessageBody, MessageKind, MessageState, TransitionReason},
    web_tools::address,
    workspace::{self, WorkspaceScope},
};
use chrono::NaiveDate;
use serde_json::json;

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

#[test]
fn e2e_lane_queue_idempotency_claim_and_complete_in_research_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config(dir.path());
    c.session = date("2026-11-26");

    let mut db = autoresearch::open(&c).unwrap().into_connection();
    let now = 1_764_150_000_000_i64;
    let body = MessageBody::ResearchRequest {
        question: "Check cash momentum stability after open.".into(),
        refs: Vec::new(),
    };

    // 1. Trading lane posts a ResearchRequest; duplicate idempotency key deduplicates cleanly.
    let first =
        lane_queue::post(&mut db, "2026-11-26", "req-key-1", &body, now, 3_600_000, 8).unwrap();
    assert!(!first.deduped);
    assert_eq!(first.message.kind, MessageKind::ResearchRequest);
    assert_eq!(first.message.state, MessageState::Queued);

    let dup = lane_queue::post(
        &mut db,
        "2026-11-26",
        "req-key-1",
        &body,
        now + 1_000,
        3_600_000,
        8,
    )
    .unwrap();
    assert!(dup.deduped);
    assert_eq!(first.message.id, dup.message.id);

    // 2. Compare-and-set transition: Queued -> Running -> Done leaves audit trail.
    assert!(
        lane_queue::transition(
            &mut db,
            &first.message.id,
            MessageState::Queued,
            MessageState::Running,
            TransitionReason::Claimed,
            Some("turn-research-1"),
            now + 2_000,
        )
        .unwrap()
    );
    assert!(
        lane_queue::transition(
            &mut db,
            &first.message.id,
            MessageState::Running,
            MessageState::Done,
            TransitionReason::Completed,
            Some("turn-research-1"),
            now + 5_000,
        )
        .unwrap()
    );
    let reloaded = lane_queue::load(&db, &first.message.id).unwrap().unwrap();
    assert_eq!(reloaded.state, MessageState::Done);

    // 3. Playbooks cover every trigger; a trigger is a durable lane job, and
    //    a second trigger with the same key supersedes the waiting job in place.
    use crate::runtime::agent::triggers::{Trigger, TriggerKind, TriggerSettings};
    let trigger = Trigger::new(TriggerKind::PreOpen, "pre_open", now);
    assert_eq!(playbooks::for_trigger(&trigger).name, "pre_open");
    let mut store = autoresearch::open(&c).unwrap();
    let settings = TriggerSettings::default();
    let losing = |at| Trigger::new(TriggerKind::StrategyHealth, "losing", at);
    let first = jobs::enqueue(&mut store, &c, &settings, &losing(now), now).unwrap();
    let again = jobs::enqueue(&mut store, &c, &settings, &losing(now + 1), now + 1).unwrap();
    let slot = Trigger::new(TriggerKind::Schedule, "midday", now);
    let other = jobs::enqueue(&mut store, &c, &settings, &slot, now).unwrap();
    assert_eq!(first.id, again.id);
    assert_ne!(first.id, other.id);
    assert_eq!(jobs::trigger(&again).unwrap().observed_ms, now + 1);
    let batch = store
        .claim_jobs(c.session, Lane::Desk.as_str(), now + 2)
        .unwrap();
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].id, first.id);
    assert_eq!(
        store
            .claim_jobs(c.session, Lane::Desk.as_str(), now + 2)
            .unwrap()[0]
            .id,
        other.id
    );
}

#[test]
fn e2e_workspace_isolation_and_web_tools_ssrf_guard() {
    // 1. Web tools URL guard refuses loopback, private IPs, metadata endpoints, and non-HTTPS.
    for blocked in [
        "http://127.0.0.1:8771/api/v1/health",
        "https://169.254.169.254/latest/meta-data/",
        "https://10.0.0.1/internal",
        "https://[::1]/secret",
        "file:///etc/passwd",
    ] {
        assert!(
            address::check_url(blocked).is_err(),
            "SSRF guard must refuse {blocked}"
        );
    }

    // Calls a model sends together are spaced out by min_interval_ms instead
    // of refused; the per-run budget still ends them.
    let pacing = crate::runtime::web_tools::WebToolsSettings {
        max_calls_per_run: 3,
        ..Default::default()
    };
    let mut budget = crate::runtime::web_tools::WebToolBudget::default();
    let waits: Vec<u128> = (0..3)
        .map(|_| budget.check(&pacing, 5_000).unwrap().as_millis())
        .collect();
    assert_eq!(waits, [0, 1_000, 2_000]);
    assert_eq!(
        budget.check(&pacing, 9_000).unwrap_err().to_string(),
        "web_tool_budget_exhausted"
    );

    // 2. Lane workspace allows bounded writes under notes/ and rejects traversal & symlinks.
    let dir = tempfile::tempdir().unwrap();
    let settings: workspace::WorkspaceSettings =
        serde_json::from_value(json!({"enabled": true})).unwrap();
    let root = workspace::WorkspaceRoot::book(dir.path(), &settings).unwrap();
    let ws_path = workspace::ensure(&root, &settings).unwrap();
    let outside = dir.path().join("host-secret.txt");
    std::fs::write(&outside, "never-read").unwrap();
    std::os::unix::fs::symlink(&outside, ws_path.join("notes/link.txt")).unwrap();

    let write_op = workspace::parse_tool(
        "workspace_write",
        json!({"path": "notes/memo.md", "text": "session note"}),
    )
    .unwrap();
    let written =
        workspace::execute_in_root(&root, &settings, WorkspaceScope::Decision, write_op).unwrap();
    assert_eq!(written["path"], "notes/memo.md");

    let read_op =
        workspace::parse_tool("workspace_read", json!({"path": "notes/memo.md"})).unwrap();
    let read =
        workspace::execute_in_root(&root, &settings, WorkspaceScope::Decision, read_op).unwrap();
    assert_eq!(read["text"], "session note");

    // Traversal and symlink reads must fail closed.
    let bad_traversal =
        workspace::parse_tool("workspace_read", json!({"path": "../host-secret.txt"})).and_then(
            |op| workspace::execute_in_root(&root, &settings, WorkspaceScope::Decision, op),
        );
    assert!(bad_traversal.is_err());

    let bad_link = workspace::parse_tool("workspace_read", json!({"path": "notes/link.txt"}))
        .and_then(|op| workspace::execute_in_root(&root, &settings, WorkspaceScope::Decision, op));
    assert!(bad_link.is_err());
}

#[test]
fn e2e_secret_redaction_strips_credentials_and_tokens() {
    let dirty = json!({
        "summary": "Authorization: Bearer abc123secret and sk-abcdefghijklmnopqrstuvwxyz",
        "access_token": "raw-token",
        "safe": "desk-1 risk-off"
    });
    let clean = crate::runtime::transcript::redact(&dirty);
    let text = clean.to_string();
    assert!(!text.contains("abc123secret"));
    assert!(!text.contains("raw-token"));
    assert!(!text.contains("sk-abcdefghijklmnopqrstuvwxyz"));
    assert_eq!(clean["safe"], "desk-1 risk-off");
}
