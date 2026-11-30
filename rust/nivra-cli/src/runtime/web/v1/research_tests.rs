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
            turn("fno-1", "fno"),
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

    // An existing record reads without being written.
    let research = dir.path().join("research");
    drop(nivra_store::research_memory::Store::open(&research).unwrap());
    let before = std::fs::metadata(research.join("research.sqlite"))
        .unwrap()
        .modified()
        .unwrap();
    let (_, body) = get("/api/v1/research", &session);
    assert_eq!(body["memory"]["ideas"], json!([]));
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
