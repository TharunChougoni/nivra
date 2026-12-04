use super::*;
use nivra_core::execution::ExitIntent;
use nivra_core::sleeve::Sleeve;
use nivra_store::sleeve_writer;

#[test]
fn stored_paper_cost_policy_cannot_change_on_resume() {
    let d = tempfile::tempdir().unwrap();
    let mut c = super::super::super::tests::config(d.path());
    let mut db = open_book(&c).unwrap();
    let p = load_wide(&mut db, &c).unwrap();
    assert_eq!(p.costs, c.paper_costs);
    persist(&mut db, &c, &p, start(), None, None, "prepared").unwrap();
    let original: String = db
        .query_row("SELECT body FROM state WHERE id=1", [], |r| r.get(0))
        .unwrap();
    c.paper_costs = Some(
        serde_json::from_str(include_str!("../../../../../../fixtures/paper-costs.json")).unwrap(),
    );
    assert_eq!(
        load_wide(&mut db, &c).unwrap_err().to_string(),
        "paper_cost_policy_changed"
    );
    assert_eq!(
        open_book(&c).err().unwrap().to_string(),
        "paper_cost_policy_changed"
    );
    assert_eq!(
        db.query_row("SELECT body FROM state WHERE id=1", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        original
    );
    let d2 = tempfile::tempdir().unwrap();
    let mut fresh = super::super::super::tests::config(d2.path());
    fresh.paper_costs = c.paper_costs.clone();
    let mut new_db = open_book(&fresh).unwrap();
    assert_eq!(load_wide(&mut new_db, &fresh).unwrap().costs, c.paper_costs);
}
#[test]
fn durable_terminal_corruption_and_rollback() {
    let d = tempfile::tempdir().unwrap();
    let c = super::super::super::tests::config(d.path());
    let mut db = open_book(&c).unwrap();
    let mut p = crate::runtime::tests::test_portfolio();
    p.stopped = true;
    persist(&mut db, &c, &p, start(), None, None, "stopped").unwrap();
    let loaded = load_wide(&mut db, &c).unwrap();
    assert!(loaded.stopped);
    assert!(
        !p.enter(start(), &instrument(1), &quote(start(), 100))
            .unwrap()
    );
    p.cash = a("1");
    assert!(persist(&mut db, &c, &p, start(), None, None, "bad").is_err());
    assert_eq!(load_wide(&mut db, &c).unwrap(), loaded);
    db.execute_batch("CREATE TRIGGER fail_state BEFORE UPDATE ON state BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();
    let mut current = loaded.clone();
    assert!(
        commit_quotes(
            &mut db,
            &c,
            &mut current,
            &BTreeMap::new(),
            start(),
            "rollback",
            start
        )
        .is_err()
    );
    assert_eq!(current, loaded);
}
#[test]
fn after_lock_clock_and_eod_no_invented_exit() {
    let d = tempfile::tempdir().unwrap();
    let c = super::super::super::tests::config(d.path());
    let mut db = open_book(&c).unwrap();
    let mut p = crate::runtime::tests::test_portfolio();
    let at = start();
    let i = instrument(1);
    let quotes = BTreeMap::from([(i.key.clone(), quote(at, 100))]);
    commit_quotes(&mut db, &c, &mut p, &quotes, at, "fixture", || at + 2001).unwrap();
    assert!(p.fills.is_empty());
    assert!(p.enter(at, &i, &quote(at, 100)).unwrap());
    let close = at + 360 * 60000;
    p.protect(close, &BTreeMap::new()).unwrap();
    assert_eq!(p.positions.len(), 1);
    assert!(!p.halted);
    p.protect(close, &BTreeMap::from([(i.key.clone(), quote(close, 100))]))
        .unwrap();
    assert!(p.positions.is_empty());
    p.reconcile().unwrap();
}

#[test]
fn restarting_keeps_the_consumed_bid_depth_of_a_protective_receipt() {
    let directory = tempfile::tempdir().unwrap();
    let config = super::super::super::tests::config(directory.path());
    let mut db = open_book(&config).unwrap();
    let mut book = crate::runtime::tests::test_portfolio();
    let instrument = instrument(1);
    let at = start();
    book.execute_plan(
        at,
        &instrument,
        &quote(at, 100),
        true,
        8,
        Price::parse("101").unwrap(),
        ExitIntent {
            stop: Some(Price::parse("99").unwrap()),
            ..ExitIntent::default()
        },
        "entry",
    )
    .unwrap()
    .unwrap();
    let receipt_at = at + 100;
    let mut thin = quote(receipt_at, 95);
    thin.bid_units = 2;
    thin.deeper_bids.push(nivra_core::execution::BidLevel {
        price: Price::parse("94.95").unwrap(),
        units: 2,
    });
    let receipt = BTreeMap::from([(instrument.key.clone(), thin)]);
    commit_quotes(
        &mut db,
        &config,
        &mut book,
        &receipt,
        receipt_at,
        "thin",
        || receipt_at,
    )
    .unwrap();
    assert_eq!(book.positions[&instrument.key].units, 4);
    assert_eq!(book.fills.len(), 3);

    let mut book = load_wide(&mut db, &config).unwrap();
    commit_quotes(
        &mut db,
        &config,
        &mut book,
        &receipt,
        receipt_at,
        "repeat",
        || receipt_at + 100,
    )
    .unwrap();
    assert_eq!(book.positions[&instrument.key].units, 4);
    assert_eq!(book.fills.len(), 3);

    let fresh_at = at + 300;
    let receipt = BTreeMap::from([(instrument.key.clone(), quote(fresh_at, 105))]);
    commit_quotes(
        &mut db,
        &config,
        &mut book,
        &receipt,
        fresh_at,
        "fresh",
        || fresh_at,
    )
    .unwrap();
    assert!(book.positions.is_empty());
    assert_eq!(
        book.fills.last().unwrap().exit_reason.unwrap().as_str(),
        "stop"
    );
}

/// Event authority with the given plan as its active head, as the owner path
/// leaves it after an accepted decision.
fn activate_fixture_plan(db: &mut Connection, c: &Config, p: &Portfolio, plan: &serde_json::Value) {
    if !redecision::has_authority(db).unwrap() {
        let cfg: planner::PlannerConfig = serde_json::from_value(serde_json::json!({"enabled":true,"agent":{"mode":"paper","node":"/usr/bin/node","entry":"/opt/nivra/agent/dist/src/main.js","agent_dir":"/var/lib/nivra/pi","lanes":{"equity":{"model":{"provider":"openai-codex","id":"gpt-6.1-sol"},"daily_calls":10,"daily_cost_usd":10.0,"turn_timeout_ms":10000,"max_tool_calls":40}}}})).unwrap();
        ensure_actions(db).unwrap();
        redecision::initialize(db, c, p, Some(&cfg), start()).unwrap();
        // No lane holds entry authority, so the fixture grants it to its plans.
        for sleeve in Sleeve::ALL {
            let vacant = sleeve_writer::read(db, sleeve).unwrap().unwrap();
            assert_eq!(vacant.writer(), None);
            sleeve_writer::assign(db, sleeve, Some(&vacant), Some(redecision::PI_WRITER))
                .unwrap()
                .unwrap();
        }
    }
    let mut plan = plan.clone();
    let id = plan["decision_id"].as_str().unwrap().to_owned();
    let attempt = format!("fixture-attempt-{id}");
    plan["decision_owner"] = serde_json::json!("pi");
    plan["attempt_id"] = serde_json::json!(attempt);
    plan["sleeve_writers"] = Sleeve::ALL
        .into_iter()
        .map(|sleeve| {
            let receipt = sleeve_writer::read(db, sleeve).unwrap();
            (sleeve.as_str().to_owned(), serde_json::json!(receipt))
        })
        .collect();
    let body = plan.to_string();
    db.execute(
        "INSERT INTO planner_plan VALUES(?,?)",
        rusqlite::params![id, body],
    )
    .unwrap();
    db.execute(
        "INSERT INTO planner_attempt_log VALUES(?,?,'{}','planned',?)",
        rusqlite::params![
            attempt,
            format!("fixture-event-{id}"),
            serde_json::json!({"decision_id":id,"plan_sha256":digest(body.as_bytes())}).to_string()
        ],
    )
    .unwrap();
    let control: String = db
        .query_row(
            "SELECT body FROM planner_event_control WHERE id=1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let mut control: serde_json::Value = serde_json::from_str(&control).unwrap();
    control["active"] = plan["decision_id"].clone();
    db.execute(
        "UPDATE planner_event_control SET body=? WHERE id=1",
        [control.to_string()],
    )
    .unwrap();
}
#[test]
fn planned_fills_commit_freshness_decision_and_exit_intents_atomically() {
    let d = tempfile::tempdir().unwrap();
    let c = super::super::super::tests::config(d.path());
    let mut db = open_book(&c).unwrap();
    let mut p = crate::runtime::tests::test_portfolio();
    let i = instrument(1);
    let at = start();
    let input = serde_json::json!({"allowlist":[i]});
    let raw=serde_json::json!({"actions":[{"instrument_key":i.key,"side":"buy","units":2,"max_price":"101","rationale":"fixture","exit_intent":{"target":"110","stop":"90"}}],"stance":"long","notes":""}).to_string();
    let verdicts = planner::tests::validate(&raw, &p, std::slice::from_ref(&i), at).unwrap();
    fs::create_dir_all(c.directory.join("model/fixture-stale")).unwrap();
    let mut plan = serde_json::json!({"decision_id":"fixture-stale","session_binding":book_binding(&c).unwrap(),"input_hash":digest(&serde_json::to_vec(&input).unwrap()),"input":input,"fake":false,"dry_run":false,"verdicts":verdicts});
    activate_fixture_plan(&mut db, &c, &p, &plan);
    let quotes = BTreeMap::from([(i.key.clone(), quote(at, 100))]);
    commit_quotes(&mut db, &c, &mut p, &quotes, at, "fixture", || at + 2001).unwrap();
    assert!(p.fills.is_empty());
    // The refusal reason is stored beside the verdict, in the audit file and in
    // the dashboard projection; a fill carries none.
    let refused = execution_projection(&db).unwrap();
    assert_eq!(refused[0]["verdict"], "execution_gate_rejected");
    assert_eq!(refused[0]["reason"], "stale_quote");
    let audit: serde_json::Value = serde_json::from_slice(
        &fs::read(c.directory.join("model/fixture-stale/execution.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(audit[0]["reason"], "stale_quote");
    let facts = serde_json::json!({"quote_age_ms":2001,"receipt_age_ms":2001,"max_age_ms":2000});
    assert_eq!(audit[0]["facts"], facts);
    // The next decision brief restates the refusal by source, with the
    // action, the reason in plain words and the numbers the check used.
    assert_eq!(
        recent_refusals(&db, 5).unwrap(),
        vec![serde_json::json!({
            "at_ms":at + 2001,"source":{"kind":"decision","id":"fixture-stale","index":0},
            "action":{"side":"buy","instrument_key":i.key,"units":2,"max_price":"101"},
            "reason":"stale_quote","reason_text":"the quote was older than the freshness bound",
            "facts":facts,
        })]
    );
    let mut expired = plan.clone();
    expired["decision_id"] = serde_json::json!("fixture-time-expired");
    expired["verdicts"][0]["action"]["exit_intent"]["time"] = serde_json::json!(at + 1);
    fs::create_dir_all(c.directory.join("model/fixture-time-expired")).unwrap();
    activate_fixture_plan(&mut db, &c, &p, &expired);
    commit_quotes(&mut db, &c, &mut p, &quotes, at, "fixture", || at + 1).unwrap();
    assert!(p.fills.is_empty());
    assert!(p.positions.is_empty());

    plan["decision_id"] = serde_json::json!("fixture-screened");
    fs::create_dir_all(c.directory.join("model/fixture-screened")).unwrap();
    activate_fixture_plan(&mut db, &c, &p, &plan);
    commit_quotes_screened(
        &mut db,
        &c,
        &mut p,
        &quotes,
        at,
        &QuoteEvidence::recorded("fixture".into()),
        || at,
        BuyPolicy::Screen(Some(&BTreeSet::new())),
        false,
    )
    .unwrap();
    assert!(p.fills.is_empty() && !p.halted);
    let screened: String = db
        .query_row(
            "SELECT verdict FROM planner_action WHERE decision='fixture-screened'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(screened, "screen_rejected");
    // A1: an intent bound to a different book revision is refused without a
    // fill; a missing revision remains the legacy compatible behavior.
    plan["decision_id"] = serde_json::json!("fixture-stale-portfolio");
    plan["portfolio_revision"] = serde_json::json!("0".repeat(64));
    fs::create_dir_all(c.directory.join("model/fixture-stale-portfolio")).unwrap();
    activate_fixture_plan(&mut db, &c, &p, &plan);
    commit_quotes(&mut db, &c, &mut p, &quotes, at, "fixture", || at).unwrap();
    assert!(p.fills.is_empty());
    let stale: String = db
        .query_row(
            "SELECT verdict FROM planner_action WHERE decision='fixture-stale-portfolio'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stale, "portfolio_changed");
    // A policy hash that cannot be revalidated is refused explicitly.
    plan["decision_id"] = serde_json::json!("fixture-policy-changed");
    plan["portfolio_revision"] = serde_json::json!(redecision::portfolio_hash(&p).unwrap());
    plan["policy_sha256"] = serde_json::json!("a".repeat(64));
    fs::create_dir_all(c.directory.join("model/fixture-policy-changed")).unwrap();
    activate_fixture_plan(&mut db, &c, &p, &plan);
    commit_quotes(&mut db, &c, &mut p, &quotes, at, "fixture", || at).unwrap();
    assert!(p.fills.is_empty());
    let changed: String = db
        .query_row(
            "SELECT verdict FROM planner_action WHERE decision='fixture-policy-changed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(changed, "policy_changed");
    plan.as_object_mut().unwrap().remove("policy_sha256");
    plan["portfolio_revision"] = serde_json::json!(redecision::portfolio_hash(&p).unwrap());
    plan["decision_id"] = serde_json::json!("fixture-fresh");
    fs::create_dir_all(c.directory.join("model/fixture-fresh")).unwrap();
    activate_fixture_plan(&mut db, &c, &p, &plan);
    commit_quotes(&mut db, &c, &mut p, &quotes, at, "fixture", || at).unwrap();
    assert_eq!(p.fills.len(), 1);
    assert_eq!(p.fills[0].decision_id.as_deref(), Some("fixture-fresh"));
    commit_quotes(&mut db, &c, &mut p, &quotes, at, "fixture", || at).unwrap();
    assert_eq!(p.fills.len(), 1);
    let close = at + 360 * 60000;
    let q = BTreeMap::from([(i.key.clone(), quote(close, 103))]);
    commit_quotes(&mut db, &c, &mut p, &q, close, "fixture", || close).unwrap();
    assert_eq!(p.positions.len(), 1); // No legacy +2% or 15:15 flatten.
    let later = close + 60000;
    let q = BTreeMap::from([(i.key.clone(), quote(later, 111))]);
    // A stock excluded from new buys still receives its protective exit.
    commit_quotes_screened(
        &mut db,
        &c,
        &mut p,
        &q,
        later,
        &QuoteEvidence::recorded("fixture".into()),
        || later,
        BuyPolicy::Screen(Some(&BTreeSet::new())),
        false,
    )
    .unwrap();
    assert!(p.positions.is_empty());
    assert_eq!(p.fills[1].decision_id.as_deref(), Some("fixture-fresh"));
    p.reconcile().unwrap();
    assert!(
        c.directory
            .join("model/fixture-fresh/execution.json")
            .exists()
    );
}
#[test]
fn event_planning_suspends_old_actions_without_interrupting_protection() {
    for fault in [
        "none",
        "missing_control",
        "malformed_verdict",
        "malformed_allowlist",
        "audit_projection",
        "missing_actions",
        "observer",
    ] {
        let d = tempfile::tempdir().unwrap();
        let c = super::super::super::tests::config(d.path());
        let mut db = open_book(&c).unwrap();
        let mut p = crate::runtime::tests::test_portfolio();
        let at = start();
        let i = instrument(1);
        let second = instrument(2);
        let raw=serde_json::json!({"actions":[{"instrument_key":i.key,"side":"buy","units":1,"max_price":"101","rationale":"fixture","exit_intent":{"target":"110","stop":"90"}},{"instrument_key":second.key,"side":"buy","units":1,"max_price":"101","rationale":"fixture","exit_intent":{"stop":"90"}}],"stance":"long","notes":""}).to_string();
        let input = serde_json::json!({"allowlist":[i,second]});
        let plan = serde_json::json!({"decision_id":"fixture-predecessor","session_binding":book_binding(&c).unwrap(),"input_hash":digest(&serde_json::to_vec(&input).unwrap()),"input":input,"fake":false,"dry_run":false,"verdicts":planner::tests::validate(&raw,&p,&[i.clone(),second.clone()],at).unwrap()});
        fs::create_dir_all(c.directory.join("model/fixture-predecessor")).unwrap();
        activate_fixture_plan(&mut db, &c, &p, &plan);
        commit_quotes(
            &mut db,
            &c,
            &mut p,
            &BTreeMap::from([(i.key.clone(), quote(at, 100))]),
            at,
            "fixture",
            || at,
        )
        .unwrap();
        assert_eq!(p.positions.len(), 1);
        assert_eq!(p.fills.len(), 1);
        let cfg:planner::PlannerConfig=serde_json::from_value(serde_json::json!({"enabled":true,"agent":{"mode":"paper","node":"/usr/bin/node","entry":"/opt/nivra/agent/dist/src/main.js","agent_dir":"/var/lib/nivra/pi","lanes":{"equity":{"model":{"provider":"openai-codex","id":"gpt-6.1-sol"},"daily_calls":10,"daily_cost_usd":10.0,"turn_timeout_ms":10000,"max_tool_calls":40}}}})).unwrap();
        let claim = redecision::pending_fixture(&mut db, &c, &p, at + 1000);
        assert_eq!(claim.predecessor.as_deref(), Some("fixture-predecessor"));
        if fault == "missing_control" {
            db.execute_batch("DELETE FROM planner_event_control;")
                .unwrap();
        }
        if [
            "malformed_verdict",
            "malformed_allowlist",
            "audit_projection",
        ]
        .contains(&fault)
        {
            // A failed digest settles the claim without changing the head.
            let mut current = plan.clone();
            current["decision_id"] = serde_json::json!("fixture-successor");
            if fault == "audit_projection" {
                current["verdicts"] = serde_json::json!([]);
            }
            redecision::fail_pending_fixture(&mut db, &claim);
            // A newer accepted plan is the active head; its damaged evidence
            // is read on the next tick.
            db.execute(
                "INSERT INTO planner_plan VALUES(?,?)",
                rusqlite::params!["fixture-successor", current.to_string()],
            )
            .unwrap();
            let control: String = db
                .query_row(
                    "SELECT body FROM planner_event_control WHERE id=1",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let mut control: serde_json::Value = serde_json::from_str(&control).unwrap();
            control["active"] = serde_json::json!("fixture-successor");
            db.execute(
                "UPDATE planner_event_control SET body=? WHERE id=1",
                [control.to_string()],
            )
            .unwrap();
            if fault == "malformed_verdict" {
                current["verdicts"] = serde_json::json!([{}]);
            }
            if fault == "malformed_allowlist" {
                current["input"]["allowlist"][0]["tick"] = serde_json::json!("not a price");
                current["input_hash"] =
                    serde_json::json!(digest(&serde_json::to_vec(&current["input"]).unwrap()));
            }
            db.execute(
                "UPDATE planner_plan SET body=? WHERE id=?",
                rusqlite::params![
                    current.to_string(),
                    current["decision_id"].as_str().unwrap()
                ],
            )
            .unwrap();
            if fault == "audit_projection" {
                let path = c
                    .directory
                    .join("model")
                    .join(current["decision_id"].as_str().unwrap());
                fs::create_dir_all(path.join("execution.tmp")).unwrap();
            }
        }
        if fault == "missing_actions" {
            db.execute_batch("DROP TABLE planner_action;").unwrap();
        }
        if fault == "observer" {
            let mut settings = Some(cfg.clone());
            let mut settings_fallback = None;
            let mut settings_reason = None;
            contain_event_error(
                Err("fixture-invalid-event-state".into()),
                &mut db,
                &c,
                &mut p,
                &mut settings,
                &mut settings_fallback,
                &mut settings_reason,
                at + 1200,
            )
            .unwrap();
            assert!(settings.is_none());
            assert!(settings_fallback.is_some());
            assert_eq!(settings_reason, Some("planner_integrity_failure"));
        }
        let later = at + 1500;
        let quotes = BTreeMap::from([
            (i.key.clone(), quote(later, 111)),
            (second.key.clone(), quote(later, 100)),
        ]);
        commit_quotes(&mut db, &c, &mut p, &quotes, later, "fixture", || later).unwrap();
        assert!(p.positions.is_empty(), "{fault}");
        assert_eq!(p.fills.len(), 2);
        assert!(!p.fills[1].buy);
        assert_eq!(p.halted, fault != "none");
        if fault == "missing_actions" {
            assert!(
                !db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='planner_action')",
                    [],
                    |r| r.get::<_, bool>(0)
                )
                .unwrap()
            );
        } else {
            let rows:i64=db.query_row("SELECT count(*) FROM planner_action WHERE decision='fixture-predecessor' AND idx=1",[],|r|r.get(0)).unwrap();
            assert_eq!(rows, 0); // Its second action never executes while suspended or damaged.
        }
        p.reconcile().unwrap();
        let saved = load_wide(&mut db, &c).unwrap();
        assert_eq!(p, saved);
    }
}

#[test]
fn saved_plan_sells_share_depth_and_keep_their_minimum_price() {
    let d = tempfile::tempdir().unwrap();
    let c = super::super::super::tests::config(d.path());
    let mut db = open_book(&c).unwrap();
    let mut p = crate::runtime::tests::test_portfolio();
    let i = instrument(1);
    let at = start();
    let mut q = quote(at, 100);
    p.execute_plan(
        at,
        &i,
        &q,
        true,
        6,
        Price::parse("101").unwrap(),
        ExitIntent::default(),
        "entry",
    )
    .unwrap()
    .unwrap();
    q.bid_units = 2;
    q.deeper_bids.push(nivra_core::execution::BidLevel {
        price: Price::parse("95").unwrap(),
        units: 1,
    });
    let actions: Vec<_> = [(2, "90"), (1, "98"), (2, "90")]
        .into_iter()
        .map(|(units, limit)| {
            serde_json::json!({"instrument_key":i.key,"side":"sell","units":units,
            "max_price":limit,"rationale":"fixture","exit_intent":{}})
        })
        .collect();
    let raw = serde_json::json!({"actions":actions,"stance":"hold","notes":""});
    let verdicts =
        planner::tests::validate(&raw.to_string(), &p, std::slice::from_ref(&i), at).unwrap();
    let input = serde_json::json!({"allowlist":[i]});
    let plan = serde_json::json!({
        "decision_id":"fixture-depth","session_binding":book_binding(&c).unwrap(),
        "input_hash":digest(&serde_json::to_vec(&input).unwrap()),"input":input,
        "fake":false,"dry_run":false,"verdicts":verdicts,
    });
    fs::create_dir_all(c.directory.join("model/fixture-depth")).unwrap();
    activate_fixture_plan(&mut db, &c, &p, &plan);
    let quotes = BTreeMap::from([(i.key.clone(), q)]);
    commit_quotes(&mut db, &c, &mut p, &quotes, at, "fixture", start).unwrap();
    let actions = execution_projection(&db).unwrap();
    assert_eq!(actions[2]["verdict"], "filled");
    assert_eq!(actions[1]["reason"], "price_below_min");
    assert_eq!(actions[0]["reason"], "insufficient_depth");
    assert_eq!(p.positions[&i.key].units, 4);
    p.reconcile().unwrap();
}

/// A saved option plan fills only under the writer generation it was saved
/// with; protection then exits the lot whoever holds the sleeve.
#[test]
fn an_option_fill_requires_the_writer_generation_its_plan_was_saved_with() {
    use nivra_core::decision::OptionEntryTerms;
    use nivra_core::market::{InstrumentKind, OptionCatalog, OptionContract, Segment};
    use nivra_core::time::ExchangeDate;

    let d = tempfile::tempdir().unwrap();
    let mut c = super::super::super::tests::config(d.path());
    c.nifty_options.enabled = true;
    c.nifty_options.underlying_key = "NSE_INDEX|Nifty 50".into();
    c.quote_keys.prefixes.push("NSE_FO|".into());
    c.capital = Some(a("30000"));
    c.sleeves = crate::runtime::tests::test_sleeves("10000", "20000");
    let example: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../../packaging/rust/paper-current.example.json"
    ))
    .unwrap();
    c.paper_costs_by_segment.insert(
        Segment::NseFo,
        serde_json::from_value(example["paper_costs_by_segment"]["NSE_FO"].clone()).unwrap(),
    );
    let at = start() + 45 * 60_000;
    let contract = OptionContract {
        key: "NSE_FO|26000CE".into(),
        symbol: "NIFTY 26000 CE 20 OCT 26".into(),
        underlying_key: c.nifty_options.underlying_key.clone(),
        underlying_symbol: "NIFTY".into(),
        expiry: ExchangeDate::parse("2026-10-20").unwrap(),
        strike: Price::parse("26000").unwrap(),
        option: InstrumentKind::Call,
        lot_size: 65,
        tick: Price::parse("0.05").unwrap(),
        freeze_quantity: Some(1800),
        weekly: true,
    };
    let instrument = Instrument {
        etf: false,
        key: contract.key.clone(),
        symbol: contract.symbol.clone(),
        tick: contract.tick,
        series: "CE".into(),
    };
    let catalog = OptionCatalog::try_new(
        ExchangeDate::from_date(c.session).unwrap(),
        &contract.underlying_key,
        &contract.underlying_symbol,
        contract.expiry,
        contract.strike,
        [contract.clone()],
    )
    .unwrap();
    let terms = OptionEntryTerms::capture(&catalog, &contract.key).unwrap();
    let input = serde_json::json!({
        "allowlist":[instrument],"option_entry_terms":{(&contract.key):terms}
    });
    let raw = serde_json::json!({"actions":[{
        "instrument_key":contract.key,"side":"buy","units":65,"max_price":"101",
        "rationale":"fixture","exit_intent":{"target":"110","stop":"90"}
    }]})
    .to_string();
    let mut db = open_book(&c).unwrap();
    let mut p = load_wide(&mut db, &c).unwrap();
    p.options = Some(catalog);
    let verdicts =
        planner::tests::validate(&raw, &p, std::slice::from_ref(&instrument), at).unwrap();
    assert!(verdicts[0].action.is_some(), "{}", verdicts[0].reason);
    let option_quote = |now: i64, price: &str| {
        BTreeMap::from([(
            contract.key.clone(),
            Quote {
                bid: Price::parse(price).unwrap(),
                ask: Price::parse(price).unwrap(),
                bid_units: 65,
                deeper_bids: Vec::new(),
                ask_units: 65,
                source: now,
                receipt: now,
            },
        )])
    };
    let reassign = |db: &Connection, writer: Option<&str>| {
        let current = sleeve_writer::read(db, Sleeve::Options).unwrap().unwrap();
        sleeve_writer::assign(db, Sleeve::Options, Some(&current), writer)
            .unwrap()
            .unwrap();
    };
    for (step, expected, fills) in [
        (0, "sleeve_writer_stale", 0),
        (1, "sleeve_writer_unauthorized", 0),
        (2, "filled", 1),
    ] {
        let now = at + step * 1000;
        let id = format!("option-{step}");
        if expected == "sleeve_writer_unauthorized" {
            reassign(&db, Some("other"));
        }
        let plan = serde_json::json!({
            "decision_id":id,"session_binding":book_binding(&c).unwrap(),
            "input_hash":digest(&serde_json::to_vec(&input).unwrap()),"input":input,
            "fake":false,"dry_run":false,"verdicts":verdicts,
        });
        activate_fixture_plan(&mut db, &c, &p, &plan);
        if expected == "sleeve_writer_stale" {
            reassign(&db, Some("other"));
            reassign(&db, Some(redecision::PI_WRITER));
        }
        for _ in 0..2 {
            let quotes = option_quote(now, "100");
            commit_quotes(&mut db, &c, &mut p, &quotes, now, "option quote", || now).unwrap();
        }
        let verdict: String = db
            .query_row(
                "SELECT verdict FROM planner_action WHERE decision=? AND idx=0",
                [&id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(verdict, expected);
        assert_eq!(p.fills.len(), fills);
        if expected == "sleeve_writer_unauthorized" {
            reassign(&db, Some(redecision::PI_WRITER));
        }
    }

    reassign(&db, None);
    let now = at + 3000;
    let quotes = option_quote(now, "89");
    commit_quotes(&mut db, &c, &mut p, &quotes, now, "option stop", || now).unwrap();
    assert!(p.positions.is_empty());
    assert_eq!(
        p.fills.last().unwrap().exit_reason.unwrap().as_str(),
        "stop"
    );
}
