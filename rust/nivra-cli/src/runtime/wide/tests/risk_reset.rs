use super::*;
use nivra_core::{
    execution::ExitIntent,
    finance::Price,
    risk::{Equity, RiskLatch, RiskMode, RiskPolicy, RiskReason},
};
use std::os::unix::fs::PermissionsExt;

const EVENT: &str = "operator_risk_reset_confirmed_paper_review";

fn policy() -> RiskPolicy {
    let fragment: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../../packaging/rust/risk.fragment.json"
    ))
    .unwrap();
    serde_json::from_value(fragment["risk"].clone()).unwrap()
}

fn write_planner(c: &Config, risk: &RiskPolicy) {
    let planner = serde_json::json!({
        "enabled": true,
        "model_led": false,
        "risk": serde_json::to_value(risk).unwrap(),
        "agent": {
            "mode": "paper",
            "node": "/usr/bin/node",
            "entry": "/opt/nivra/agent/dist/src/main.js",
            "agent_dir": "/var/lib/nivra/pi",
            "lanes": {
                "equity": {
                    "model": {"provider": "openai-codex", "id": "gpt-6.1-sol"},
                    "daily_calls": 10,
                    "daily_cost_usd": 10.0,
                    "turn_timeout_ms": 10000,
                    "max_tool_calls": 40
                }
            }
        }
    });
    fs::write(
        c.planner_config.as_ref().unwrap(),
        serde_json::to_vec(&planner).unwrap(),
    )
    .unwrap();
}

fn configured(dir: &Path, risk: &RiskPolicy) -> Config {
    let mut c = super::super::super::tests::config(dir);
    let path = dir.join("planner.json");
    c.planner_config = Some(path);
    write_planner(&c, risk);
    c
}

fn latch() -> RiskLatch {
    RiskLatch {
        reason: RiskReason::DailyLoss,
        at_ms: start() + 1000,
        loss: a("250"),
        limit: a("100"),
    }
}

/// A book that bought ten units and stopped out lower, so its equity is below
/// the session baseline the latch was set against.
fn stopped_out(dir: &Path, risk: &RiskPolicy) -> (Config, Portfolio) {
    let c = configured(dir, risk);
    let mut db = open_book(&c).unwrap();
    let mut p = load_wide(&mut db, &c).unwrap();
    assert!(
        p.execute_plan(
            start(),
            &instrument(1),
            &quote(start(), 100),
            true,
            10,
            Price::parse("101").unwrap(),
            ExitIntent {
                stop: Some(Price::parse("80").unwrap()),
                target: None,
                time: None,
            },
            "risk-reset-entry",
        )
        .unwrap()
        .is_ok()
    );
    p.protect(
        start() + 1000,
        &std::collections::BTreeMap::from([(instrument(1).key, quote(start() + 1000, 75))]),
    )
    .unwrap();
    assert!(p.positions.is_empty());
    (c, p)
}

fn close(p: &mut Portfolio) {
    assert!(nivra_core::decision::close_portfolio(p));
    p.stopped = true;
    p.health = "closed".into();
}

#[test]
fn risk_reset_clears_the_latch_and_moves_the_baselines() {
    let d = tempfile::tempdir().unwrap();
    let (c, mut p) = stopped_out(d.path(), &policy());
    let cash = p.cash;
    let expected_loss = a("5000").checked_sub(cash).unwrap();
    p.risk.as_mut().unwrap().latch = Some(latch());
    close(&mut p);
    let mut db = open_book(&c).unwrap();
    persist(&mut db, &c, &p, start() + 2000, None, None, "closed").unwrap();
    drop(db);

    assert_eq!(
        failure_code(risk_reset(&c, false).unwrap_err().as_ref()),
        "risk_reset_confirm_paper_review_required"
    );
    let receipt = risk_reset(&c, true).unwrap();
    assert_eq!(receipt["paper_only"], true);
    assert_eq!(receipt["live_enabled"], false);
    assert_eq!(receipt["session"], "2026-10-16");
    assert_eq!(receipt["mode_before"], "reducing");
    assert_eq!(receipt["mode_after"], "active");
    assert_eq!(receipt["latch_before"]["reason"], "daily_loss");
    assert_eq!(receipt["latch_after"], serde_json::Value::Null);
    assert_eq!(receipt["daily_loss_at_reset"], expected_loss.to_string());
    // The high-water mark had not moved yet, so the reset also clears the drawdown.
    assert_eq!(receipt["drawdown_at_reset"], expected_loss.to_string());
    assert_eq!(receipt["baseline_before"]["realised"], "5000");
    assert_eq!(receipt["baseline_after"]["realised"], cash.to_string());
    assert_eq!(receipt["high_water_after"], cash.to_string());
    assert_eq!(receipt["book_closed"], true);
    assert_eq!(receipt["open_positions"], 0);
    assert_eq!(receipt["audit_event"], EVENT);
    assert!(
        receipt["reset_by"]
            .as_str()
            .is_some_and(|user| !user.is_empty())
    );

    let mut db = open_book(&c).unwrap();
    let reloaded = load_wide(&mut db, &c).unwrap();
    let state = reloaded.risk.as_ref().unwrap();
    assert!(state.latch.is_none());
    assert_eq!(state.baseline, Equity::settled(cash));
    assert_eq!(state.high_water, cash);
    assert_eq!(reloaded.risk_mode(), RiskMode::Active);
    let body: String = db
        .query_row("SELECT body FROM ticks WHERE event=?1", [EVENT], |r| {
            r.get::<_, String>(0)
        })
        .unwrap();
    assert!(!body.contains(d.path().to_str().unwrap()));
    let audit: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(audit["mode_before"], "reducing");
    assert_eq!(audit["mode_after"], "active");
    assert_eq!(audit["session"], "2026-10-16");
    assert_eq!(audit["reset_by"], receipt["reset_by"]);
    assert_eq!(audit["command"], receipt["command"]);
    assert_eq!(audit["daily_loss_at_reset"], expected_loss.to_string());
    assert_ne!(audit["prior_state_sha256"], audit["current_state_sha256"]);
    drop(db);

    let diagnostics = fs::read_to_string(c.directory.join("diagnostics.ndjson")).unwrap();
    let line: serde_json::Value =
        serde_json::from_str(diagnostics.lines().next().unwrap()).unwrap();
    assert_eq!(line["event"], "risk_reset");
    assert_eq!(line["mode_before"], "reducing");
    assert_eq!(line["mode_after"], "active");
    assert_eq!(line["session"], "2026-10-16");
    assert_eq!(line["user"], receipt["reset_by"]);
    assert!(!diagnostics.contains(d.path().to_str().unwrap()));

    // The latch was cleared above, so a second reviewed reset has nothing to do.
    assert_eq!(
        failure_code(risk_reset(&c, true).unwrap_err().as_ref()),
        "risk_reset_no_active_latch"
    );
}

#[test]
fn risk_reset_refuses_a_missing_unreadable_or_unwritable_book() {
    let d = tempfile::tempdir().unwrap();
    let c = configured(d.path(), &policy());
    assert_eq!(
        failure_code(risk_reset(&c, true).unwrap_err().as_ref()),
        "risk_reset_book_missing"
    );

    let mut db = open_book(&c).unwrap();
    let mut p = load_wide(&mut db, &c).unwrap();
    p.risk.as_mut().unwrap().latch = Some(latch());
    close(&mut p);
    persist(&mut db, &c, &p, start(), None, None, "closed").unwrap();
    drop(db);

    let path = c.directory.join("paper.sqlite");
    fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
    assert_eq!(
        failure_code(risk_reset(&c, true).unwrap_err().as_ref()),
        "risk_reset_book_unwritable"
    );
    fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    assert_eq!(
        failure_code(risk_reset(&c, true).unwrap_err().as_ref()),
        "risk_reset_book_unreadable"
    );
    fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

    // Every refusal above left the latch and the baselines in place.
    let mut db = open_book(&c).unwrap();
    let kept = load_wide(&mut db, &c).unwrap();
    assert_eq!(kept.risk.as_ref().unwrap().latch, Some(latch()));
    drop(db);
    assert!(risk_reset(&c, true).is_ok());
}

#[test]
fn risk_reset_refuses_an_open_book_or_held_positions_until_the_policy_allows() {
    // An open flat book needs `allow_reset_while_open`.
    let d = tempfile::tempdir().unwrap();
    let mut risk = policy();
    let c = configured(d.path(), &risk);
    let mut db = open_book(&c).unwrap();
    let mut p = load_wide(&mut db, &c).unwrap();
    p.risk.as_mut().unwrap().latch = Some(latch());
    p.stopped = true;
    persist(&mut db, &c, &p, start(), None, None, "operator_stopped").unwrap();
    drop(db);
    assert_eq!(
        failure_code(risk_reset(&c, true).unwrap_err().as_ref()),
        "risk_reset_book_open"
    );
    risk.allow_reset_while_open = true;
    write_planner(&c, &risk);
    let cash = p.cash;
    let receipt = risk_reset(&c, true).unwrap();
    assert_eq!(receipt["mode_before"], "reducing");
    assert_eq!(receipt["mode_after"], "active");
    assert_eq!(receipt["book_closed"], false);
    let mut db = open_book(&c).unwrap();
    let reopened = load_wide(&mut db, &c).unwrap();
    assert!(reopened.risk.as_ref().unwrap().latch.is_none());
    assert_eq!(
        reopened.risk.as_ref().unwrap().baseline,
        Equity::settled(cash)
    );
    assert_eq!(reopened.risk_mode(), RiskMode::Active);
    drop(db);

    // A book still holding a position needs `allow_reset_with_positions`.
    let d = tempfile::tempdir().unwrap();
    let mut risk = policy();
    let c = configured(d.path(), &risk);
    let mut db = open_book(&c).unwrap();
    let mut p = load_wide(&mut db, &c).unwrap();
    assert!(
        p.execute_plan(
            start(),
            &instrument(1),
            &quote(start(), 100),
            true,
            10,
            Price::parse("101").unwrap(),
            ExitIntent {
                stop: Some(Price::parse("80").unwrap()),
                target: None,
                time: None,
            },
            "risk-reset-held",
        )
        .unwrap()
        .is_ok()
    );
    p.risk.as_mut().unwrap().latch = Some(latch());
    close(&mut p);
    persist(&mut db, &c, &p, start(), None, None, "closed").unwrap();
    drop(db);
    assert_eq!(
        failure_code(risk_reset(&c, true).unwrap_err().as_ref()),
        "risk_reset_positions_held"
    );
    risk.allow_reset_with_positions = true;
    write_planner(&c, &risk);
    let receipt = risk_reset(&c, true).unwrap();
    assert_eq!(receipt["book_closed"], true);
    assert_eq!(receipt["open_positions"], 1);
    let mut db = open_book(&c).unwrap();
    let held = load_wide(&mut db, &c).unwrap();
    let state = held.risk.as_ref().unwrap();
    assert!(state.latch.is_none());
    assert_eq!(
        state.baseline.realised,
        held.cash.checked_add(held.exposure().unwrap()).unwrap()
    );
    assert_eq!(state.baseline.marked, Some(held.equity().unwrap()));
    assert_eq!(state.high_water, held.equity().unwrap());
    assert_eq!(held.risk_mode(), RiskMode::Active);
}

#[test]
fn resume_never_clears_a_risk_latch_and_a_reviewed_reset_does() {
    let d = tempfile::tempdir().unwrap();
    let mut risk = policy();
    risk.allow_reset_while_open = true;
    let c = configured(d.path(), &risk);
    let mut db = open_book(&c).unwrap();
    let mut p = load_wide(&mut db, &c).unwrap();
    p.stopped = true;
    p.health = "operator_stopped".into();
    p.risk.as_mut().unwrap().latch = Some(latch());
    persist(&mut db, &c, &p, start(), None, None, "operator_stopped").unwrap();
    drop(db);

    resume(&c, true).unwrap();
    let mut db = open_book(&c).unwrap();
    let resumed = load_wide(&mut db, &c).unwrap();
    assert!(!resumed.stopped);
    assert_eq!(resumed.risk_mode(), RiskMode::Reducing);
    assert_eq!(resumed.risk.as_ref().unwrap().latch, Some(latch()));
    drop(db);

    let receipt = risk_reset(&c, true).unwrap();
    assert_eq!(receipt["mode_before"], "reducing");
    assert_eq!(receipt["mode_after"], "active");
    assert_eq!(receipt["book_closed"], false);
    let mut db = open_book(&c).unwrap();
    let reset = load_wide(&mut db, &c).unwrap();
    assert!(reset.risk.as_ref().unwrap().latch.is_none());
    assert_eq!(reset.risk_mode(), RiskMode::Active);
}
