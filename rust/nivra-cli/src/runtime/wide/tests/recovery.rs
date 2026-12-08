use super::*;

fn issue_137_planner_config(dir: &std::path::Path) -> (Config, planner::PlannerConfig) {
    let mut c = super::super::super::tests::config(dir);
    let cfg: planner::PlannerConfig = serde_json::from_value(serde_json::json!({"enabled":true,"agent":{"mode":"paper","node":"/usr/bin/node","entry":"/opt/nivra/agent/dist/src/main.js","agent_dir":"/var/lib/nivra/pi","lanes":{"desk":{"model":{"provider":"openai-codex","id":"gpt-6.1-sol"},"daily_calls":10,"daily_cost_usd":10.0,"turn_timeout_ms":10000,"max_tool_calls":40}}}})).unwrap();
    let file = dir.join("planner.json");
    fs::write(&file, serde_json::to_vec(&cfg).unwrap()).unwrap();
    c.planner_config = Some(file);
    (c, cfg)
}
#[test]
fn closed_flat_planner_halt_is_recovered_without_financial_change() {
    let d = tempfile::tempdir().unwrap();
    let (c, cfg) = super::super::super::decision::decision_fixture_config(d.path());
    cfg.validate_pi_lanes().unwrap();
    let mut db = open_book(&c).unwrap();
    let mut p = load_wide(&mut db, &c).unwrap();
    p.closed = true;
    p.stopped = true;
    p.halted = true;
    p.health = "planner_authority_invalid_recovery_required".into();
    let cash = p.cash;
    let high_water = p.high_water;
    persist(
        &mut db,
        &c,
        &p,
        start(),
        None,
        None,
        "planner_authority_invalid",
    )
    .unwrap();
    drop(db);

    assert_eq!(
        planner_recover(&c, false).unwrap_err().to_string(),
        "planner_recover_confirm_paper_review_required"
    );
    planner_recover(&c, true).unwrap();

    let mut db = open_book(&c).unwrap();
    let recovered = load_wide(&mut db, &c).unwrap();
    assert!(recovered.closed && recovered.stopped && !recovered.halted);
    assert_eq!(recovered.health, "closed");
    assert_eq!(recovered.cash, cash);
    assert_eq!(recovered.high_water, high_water);
    assert!(recovered.positions.is_empty() && recovered.fills.is_empty());
    let body: String = db
            .query_row(
                "SELECT body FROM ticks WHERE event='operator_planner_recovery_confirmed_paper_review' ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
    let audit: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(audit["mode"], "closed_flat");
    assert_eq!(audit["financial_state_unchanged"], true);
    assert_eq!(audit["halted"], false);
}
#[test]
fn halted_model_led_book_enters_reviewed_protection_only_mode() {
    let d = tempfile::tempdir().unwrap();
    let (c, cfg) = super::super::super::decision::decision_fixture_config(d.path());
    cfg.validate_pi_lanes().unwrap();
    let mut db = open_book(&c).unwrap();
    let mut p = load_wide(&mut db, &c).unwrap();
    p.model_led = true;
    assert!(
        p.enter(start(), &instrument(1), &quote(start(), 100))
            .unwrap()
    );
    p.halted = true;
    p.health = "planner_authority_invalid_recovery_required".into();
    let cash = p.cash;
    let fills = p.fills.clone();
    persist(
        &mut db,
        &c,
        &p,
        start(),
        None,
        None,
        "planner_authority_invalid",
    )
    .unwrap();
    drop(db);

    assert_eq!(
        planner_recover_protection_only(&c, false)
            .unwrap_err()
            .to_string(),
        "planner_recover_confirm_paper_review_required"
    );
    planner_recover_protection_only(&c, true).unwrap();

    let mut db = open_book(&c).unwrap();
    let recovered = load_wide(&mut db, &c).unwrap();
    assert!(recovered.halted);
    assert!(!recovered.stopped);
    assert_eq!(recovered.health, "risk_halted_protective_exits_only");
    assert_eq!(recovered.positions.len(), 1);
    assert_eq!(recovered.cash, cash);
    assert_eq!(recovered.fills, fills);
    // The halt remains authoritative: no new entry can open.
    let body: String = db
        .query_row(
            "SELECT body FROM ticks WHERE event='operator_planner_protection_only_confirmed_paper_review' ORDER BY id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let audit: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(audit["mode"], "protection_only");
    assert_eq!(audit["financial_state_unchanged"], true);
    assert_eq!(audit["entries_blocked"], true);
    assert_eq!(audit["halted"], true);
}
#[test]
fn planner_incident_never_halts_a_closed_book() {
    let d = tempfile::tempdir().unwrap();
    let (c, _) = issue_137_planner_config(d.path());
    let mut db = open_book(&c).unwrap();
    let mut p = load_wide(&mut db, &c).unwrap();
    p.closed = true;
    p.stopped = true;
    p.health = "closed".into();
    persist(&mut db, &c, &p, start(), None, None, "closed").unwrap();
    // A failed policy attach after the close must not turn a closed book
    // into a planner-authority halt.
    planner_incident(
        &mut db,
        &c,
        &mut p,
        start() + 1,
        "pi_paper_service_unavailable",
    )
    .unwrap();
    assert!(!p.halted);
    assert_eq!(p.health, "closed");
    let recorded: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM ticks WHERE event='planner_incident_check')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(recorded);
}
/// A halted open book clears to operator-stopped only when it is flat; a
/// book that is only stopped has nothing to recover.
#[test]
fn open_halted_flat_book_recovers_to_operator_stopped() {
    let d = tempfile::tempdir().unwrap();
    let (c, _) = super::super::super::decision::decision_fixture_config(d.path());
    let mut db = open_book(&c).unwrap();
    let mut p = load_wide(&mut db, &c).unwrap();
    p.stopped = true;
    p.health = "operator_stopped".into();
    persist(&mut db, &c, &p, start(), None, None, "operator_stopped").unwrap();
    drop(db);
    assert_eq!(
        planner_recover(&c, true).unwrap_err().to_string(),
        "planner_recover_halt_not_eligible_book_not_halted"
    );

    let mut db = open_book(&c).unwrap();
    p.halted = true;
    p.health = "planner_authority_invalid_recovery_required".into();
    persist(
        &mut db,
        &c,
        &p,
        start(),
        None,
        None,
        "planner_authority_invalid",
    )
    .unwrap();
    drop(db);
    planner_recover(&c, true).unwrap();
    let mut db = open_book(&c).unwrap();
    let recovered = load_wide(&mut db, &c).unwrap();
    assert!(recovered.stopped && !recovered.halted);
    assert_eq!(recovered.health, "operator_stopped");
    assert_eq!(recovered.cash, p.cash);
    assert_eq!(recovered.positions, p.positions);
    assert_eq!(recovered.fills, p.fills);
}
