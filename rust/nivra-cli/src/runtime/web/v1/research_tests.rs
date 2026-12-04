use super::*;
use serde_json::{Value, json};

fn get(target: &str, session: &Path) -> (String, Value) {
    let reply = dispatch_research(target, session);
    let body = serde_json::from_slice(&reply.body).unwrap();
    (reply.code.to_string(), body)
}

fn dispatch_research(target: &str, session: &Path) -> Response {
    match router::parse(&format!("GET {target} HTTP/1.1")) {
        Ok(router::Route::Research) => research::research("", Some(session)),
        Ok(router::Route::ResearchFiles(query)) => {
            research::research_files("", query, Some(session))
        }
        other => panic!("not a research route: {other:?}"),
    }
}

#[test]
fn research_route_serves_research_turns_the_trigger_journal_and_the_record() {
    let dir = tempfile::tempdir().unwrap();
    let session = dir.path().join("2026-12-01");
    let agent = session.join("model/agent");
    std::fs::create_dir_all(&agent).unwrap();
    let turn = |id: &str, lane: &str| {
        json!({"turn_id":id,"lane":lane,"at_ms":1,"status":"ok",
            "trigger":{"kind":"strategy_search","reason":"no_accepted_strategy"},"brief":"never served"})
        .to_string()
    };
    std::fs::write(
        agent.join("turns.ndjson"),
        [
            turn("research-1", "research"),
            turn("equity-1", "equity"),
            turn("research-2", "research"),
        ]
        .join("\n"),
    )
    .unwrap();
    std::fs::write(
        agent.join("triggers.ndjson"),
        [
            json!({"event":"fired","lane":"equity","trigger":{"kind":"pre_open","reason":"choose_strategy","observed_ms":5}}),
            json!({"event":"dispatched","lane":"research","at_ms":9,"triggers":[{"kind":"strategy_search","reason":"no_accepted_strategy","observed_ms":5}]}),
            json!({"event":"gated","escalate":false,"at_ms":11,"triggers":[]}),
        ]
        .map(|line| line.to_string())
        .join("\n"),
    )
    .unwrap();

    // Without a research record the turns and journal still read.
    let (status, body) = get("/api/v1/research", &session);
    assert_eq!(status, "200 OK");
    let ids: Vec<&str> = body["turns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["turn_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["research-2", "research-1"]);
    assert!(body["turns"][0].get("brief").is_none());
    assert_eq!(body["triggers"][0]["event"], "gate_declined");
    assert_eq!(
        body["triggers"][1]["triggers"][0]["kind"],
        "strategy_search"
    );
    assert_eq!(body["triggers"][2]["lane"], "equity");
    assert_eq!(body["triggers"][2]["at_ms"], 5);
    assert_eq!(body["memory"]["unavailable"], true);
    assert_eq!(body["workspace"]["available"], false);

    // An existing record reads without being written: the memory page and the
    // lineage view, holdout metadata only, come from the same read-only open.
    let research = dir.path().join("research");
    let mut store = nivra_store::research_memory::Store::open(&research).unwrap();
    let campaign = store
        .ensure_campaign(&nivra_store::research_memory::NewCampaign {
            name: "bars-v1",
            segment: "nse_eq",
            manifest: b"{\"window\":\"frozen\"}",
            development_from: "2025-11-01".parse().unwrap(),
            development_to: "2026-11-26".parse().unwrap(),
            selection_from: "2026-08-26".parse().unwrap(),
            trial_cap: 40,
            now: 1,
        })
        .unwrap();
    let (idea, _) = store
        .record_idea(&nivra_store::research_memory::NewIdea {
            campaign_id: Some(campaign.id),
            origin_request_key: None,
            family: "breakout",
            regime: nivra_core::autoresearch::Regime::Trend,
            mechanism: "breakouts on volume",
            hypothesis: "Breakouts on volume continue for a day",
            falsifier: "Net P&L after costs is not above cash",
            comparator: "cash",
            parent_experiment_id: None,
            now: 2,
        })
        .unwrap();
    let blob = store.put_object(b"def on_bars(): pass").unwrap();
    let submission = nivra_store::research_memory::Submission {
        campaign_id: campaign.id,
        idea_id: idea.id,
        stage: nivra_core::autoresearch::Stage::Bars,
        quote_window: None,
        source_path: "scripts/breakout.py",
        source_blob: &blob,
        params_blob: &blob,
        manifest_blob: &blob,
        evaluator_digest: nivra_core::autoresearch::EVALUATOR,
        experiment_key: "exp-1",
        lease_generation: 1,
        deadline_ms: 10_000,
        day: "2026-11-27".parse().unwrap(),
        limits: nivra_core::autoresearch::DayLimits {
            variants: 4,
            turns: 4,
            calls: 20,
            usd_micros: nivra_core::autoresearch::usd_micros(1.0),
        },
        now: 3,
    };
    let (experiment, attempt) = match store.reserve(&submission).unwrap() {
        nivra_store::research_memory::Reserved::New(experiment, attempt) => (experiment, attempt),
        other => panic!("reserve did not start: {other:?}"),
    };
    let report = store.put_object(b"\"the graded report\"").unwrap();
    let score = nivra_core::autoresearch::Score {
        net_pnl: nivra_core::finance::Amount::from_integer(900),
        max_drawdown_bps: 50,
        closed_trades: 11,
        open_positions: 0,
    };
    store
        .finish(
            attempt.id,
            1,
            &nivra_store::research_memory::Outcome::Scored {
                decision: nivra_core::autoresearch::keep(
                    &score,
                    &[nivra_core::autoresearch::Comparator::Cash],
                    nivra_core::autoresearch::Rule {
                        max_drawdown_bps: 300,
                        require_flat: false,
                    },
                ),
                score,
                report_blob: report,
            },
            4,
        )
        .unwrap();
    assert!(
        store
            .freeze_finalist(
                campaign.id,
                experiment.id,
                "2026-12-01".parse().unwrap(),
                "2026-12-10".parse().unwrap(),
            )
            .unwrap()
    );
    let (_, reserved) = get("/api/v1/research", &session);
    let holdout = &reserved["lineage"]["campaigns"][0]["holdout"];
    assert_eq!(holdout["state"], "reserved");
    assert!(holdout["verdict"].is_null());
    assert!(store.open_holdout_once(campaign.id).unwrap());
    assert!(
        store
            .finish_holdout(campaign.id, "keep", Some("sealed holdout figures"))
            .unwrap()
    );
    store
        .start_shadow(
            &nivra_store::research_memory::ShadowPlan {
                version: 1,
                strategy_id: "strat-breakout-v1".into(),
                comparator_id: None,
                sessions: vec!["2026-11-27".parse().unwrap()],
                end_ms: 8_640_000_000_000,
                source_blob: blob,
                params: json!({}),
                runner_sha256: "a".repeat(64),
                engine_sha256: "b".repeat(64),
                adapter_sha256: "c".repeat(64),
                review_sha256: "d".repeat(64),
                replay_sha256: "e".repeat(64),
                inputs: json!({}),
            },
            "2026-11-27".parse().unwrap(),
        )
        .unwrap();
    drop(store);
    let db = rusqlite::Connection::open(research.join("research.sqlite")).unwrap();
    db.execute(
        "INSERT INTO promotion(candidate_experiment_id,replay_report_blob,policy_version,library_id,state,created_at_ms)
         VALUES(?1,'report','p1','lib-breakout-v1','completed',5)",
        [experiment.id],
    )
    .unwrap();
    drop(db);
    let jobs = dir.path().join("strategy-comparison-jobs");
    std::fs::create_dir_all(&jobs).unwrap();
    let comparison = |id: &str, at_ms: i64| {
        json!({
            "task_id":format!("compare-{id}"),"status":"finished","submitted_ms":at_ms,
            "plan_sha256":"f".repeat(64),"incumbent":"reference:cash",
            "requested_by":{"lane":"research","turn_id":"t","session":"2026-11-27"},
            "result":{"status":"completed","retention":{"keep":"reference:cash","challenger":"protected comparison winner","reason":"incumbent_best"}},
            "pid":1234
        })
        .to_string()
    };
    std::fs::write(
        jobs.join("1111111111111111.json"),
        comparison("1111111111111111", 9),
    )
    .unwrap();
    std::fs::write(
        jobs.join("2222222222222222.json"),
        comparison("2222222222222222", 7),
    )
    .unwrap();
    std::fs::write(jobs.join("compare-not-a-record.json"), "42").unwrap();
    std::fs::write(jobs.join("3333333333333333.json"), "{\"no_task_id\":true}").unwrap();

    let before = std::fs::metadata(research.join("research.sqlite"))
        .unwrap()
        .modified()
        .unwrap();
    let (_, body) = get("/api/v1/research", &session);
    assert_eq!(body["memory"]["ideas"][0]["id"], idea.id);
    assert_eq!(body["memory"]["experiments"][0]["id"], experiment.id);
    let lineage = &body["lineage"];
    let campaigns = lineage["campaigns"].as_array().unwrap();
    assert_eq!(campaigns.len(), 1);
    assert_eq!(campaigns[0]["name"], "bars-v1");
    assert_eq!(campaigns[0]["trials_used"], 1);
    assert_eq!(campaigns[0]["trial_cap"], 40);
    let holdout = &campaigns[0]["holdout"];
    assert_eq!(holdout["state"], "retired");
    assert_eq!(holdout["verdict"], "keep");
    assert_eq!(holdout["from"], "2026-12-01");
    assert_eq!(holdout["to"], "2026-12-10");
    let experiments = lineage["experiments"].as_array().unwrap();
    assert_eq!(experiments.len(), 1);
    assert_eq!(experiments[0]["id"], experiment.id);
    assert_eq!(experiments[0]["stage"], "bars");
    assert_eq!(experiments[0]["status"], "scored");
    assert_eq!(experiments[0]["verdict"], "keep");
    assert_eq!(
        experiments[0]["evaluator_sha256"],
        nivra_core::autoresearch::EVALUATOR
    );
    assert_eq!(
        experiments[0]["attempts"],
        json!([{ "attempt_no": 1, "state": "succeeded", "failure": null }]),
    );
    assert_eq!(
        lineage["registrations"],
        json!([{ "experiment_id": experiment.id, "library_id": "lib-breakout-v1",
                "state": "completed" }]),
    );
    let shadow = lineage["shadow"].as_array().unwrap();
    assert_eq!(shadow.len(), 1);
    assert_eq!(shadow[0]["strategy_id"], "strat-breakout-v1");
    assert_eq!(shadow[0]["state"], "running");
    assert_eq!(shadow[0]["sessions"], json!(["2026-11-27"]));
    assert_eq!(
        lineage["incumbents"],
        json!([{ "campaign_id": campaign.id, "segment": "nse_eq", "family": "breakout",
                "regime": "trend", "incumbent_experiment_id": experiment.id }]),
    );
    let comparisons = lineage["comparisons"].as_array().unwrap();
    assert_eq!(comparisons.len(), 2);
    assert_eq!(comparisons[0]["task_id"], "compare-1111111111111111",);
    assert_eq!(comparisons[0]["status"], "finished");
    assert_eq!(comparisons[0]["requested_by"]["session"], "2026-11-27");
    assert!(comparisons[0].get("result").is_none());
    assert!(comparisons[0].get("reason").is_none());
    assert_eq!(comparisons[0]["submitted_ms"], 9);
    // Only releasable evidence travels: the sealed holdout figures and any
    // leg report stay in the store and on the host.
    let text = body.to_string();
    assert!(!text.contains("sealed holdout figures"));
    assert!(!text.contains("the graded report"));
    assert!(!text.contains("protected comparison winner"));
    assert!(!text.contains("incumbent_best"));
    assert!(text.contains("compare-1111111111111111"));
    let after = std::fs::metadata(research.join("research.sqlite"))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(before, after);
}

#[test]
fn research_files_lists_and_reads_the_workspace_and_never_leaves_it() {
    let dir = tempfile::tempdir().unwrap();
    let session = dir.path().join("2026-12-01");
    std::fs::create_dir_all(&session).unwrap();
    let workspace = dir.path().join("research/workspace");
    std::fs::create_dir_all(workspace.join("strategies/vwap_trend")).unwrap();
    std::fs::create_dir_all(workspace.join("notes")).unwrap();
    std::fs::write(workspace.join("README.md"), "# Research workspace\n").unwrap();
    std::fs::write(
        workspace.join("strategies/vwap_trend/STRATEGY.md"),
        "# VWAP trend\nstatus: fallback\n",
    )
    .unwrap();
    std::fs::write(
        workspace.join("strategies/vwap_trend/blob.bin"),
        [0u8, 159, 146, 150],
    )
    .unwrap();
    std::fs::write(workspace.join(".hidden"), "secret").unwrap();
    std::fs::write(dir.path().join("outside.md"), "outside").unwrap();
    std::os::unix::fs::symlink(
        dir.path().join("outside.md"),
        workspace.join("notes/link.md"),
    )
    .unwrap();
    std::os::unix::fs::symlink(dir.path(), workspace.join("escape")).unwrap();

    let (status, root) = get("/api/v1/research/files", &session);
    assert_eq!(status, "200 OK");
    let names: Vec<(&str, &str)> = root["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["kind"].as_str().unwrap(), e["name"].as_str().unwrap()))
        .collect();
    // Directories first; hidden names and links are not listed.
    assert_eq!(
        names,
        [
            ("dir", "notes"),
            ("dir", "strategies"),
            ("file", "README.md")
        ]
    );

    let (_, doc) = get(
        "/api/v1/research/files?path=strategies%2Fvwap_trend%2FSTRATEGY.md",
        &session,
    );
    assert_eq!(doc["kind"], "file");
    assert_eq!(doc["text"], "# VWAP trend\nstatus: fallback\n");
    let (_, blob) = get(
        "/api/v1/research/files?path=strategies/vwap_trend/blob.bin",
        &session,
    );
    assert!(blob["text"].is_null());

    for (target, code) in [
        (
            "/api/v1/research/files?path=..%2Foutside.md",
            "400 Bad Request",
        ),
        (
            "/api/v1/research/files?path=strategies/../../outside.md",
            "400 Bad Request",
        ),
        ("/api/v1/research/files?path=.hidden", "400 Bad Request"),
        ("/api/v1/research/files?path=notes/link.md", "404 Not Found"),
        (
            "/api/v1/research/files?path=escape/outside.md",
            "404 Not Found",
        ),
        ("/api/v1/research/files?path=missing.md", "404 Not Found"),
    ] {
        let (status, body) = get(target, &session);
        assert_eq!(status, code, "{target}: {body}");
        assert!(body.get("text").is_none(), "{target}");
    }
}
