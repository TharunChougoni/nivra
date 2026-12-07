use super::super::planner::{self, PlannerConfig};
use super::*;
use serde_json::{Value, json};
use std::fs;

fn settings() -> WorkspaceSettings {
    serde_json::from_value(json!({"enabled": true})).unwrap()
}

fn enabled_book() -> (tempfile::TempDir, PathBuf, WorkspaceSettings) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("paper.sqlite"), b"BOOK").unwrap();
    fs::write(dir.path().join("book-identity.json"), b"{}").unwrap();
    let settings = settings();
    let root = ensure(
        &WorkspaceRoot::book(dir.path(), &settings).unwrap(),
        &settings,
    )
    .unwrap();
    (dir, root, settings)
}

#[test]
fn workspace_seeds_layout_without_touching_the_book() {
    for input in [json!("{\"limit\":2}"), json!({"limit":2}), Value::Null] {
        assert!(
            parse_tool(
                "workspace_run",
                json!({"script":"scratch/rank.luau","input":input,"input_path":null})
            )
            .is_ok()
        );
    }
    for input in [json!("[]"), json!("invalid"), json!("42")] {
        assert!(
            parse_tool(
                "workspace_run",
                json!({"script":"scratch/rank.luau","input":input,"input_path":null})
            )
            .is_err()
        );
    }
    let (dir, root, settings) = enabled_book();
    assert!(!root.join("scanner").exists());
    assert!(settings.run_allowlist.is_empty());
    for name in [
        "README.md",
        "notes",
        "skills",
        "tools",
        "data",
        "reports",
        "journal",
    ] {
        assert!(root.join(name).exists(), "{name}");
    }
    fs::write(root.join("README.md"), "operator note").unwrap();
    ensure(
        &WorkspaceRoot::book(dir.path(), &settings).unwrap(),
        &settings,
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(root.join("README.md")).unwrap(),
        "operator note"
    );
    assert_eq!(fs::read(dir.path().join("paper.sqlite")).unwrap(), b"BOOK");
    assert_eq!(
        fs::read(dir.path().join("book-identity.json")).unwrap(),
        b"{}"
    );
    let mut missing = PlannerConfig::default();
    assert!(missing.workspace.is_none());
    let before = planner::policy_bytes(&missing).unwrap();
    missing.workspace = Some(settings.clone());
    let after = planner::policy_bytes(&missing).unwrap();
    assert_ne!(before, after);

    // #222: outbound network is explicit opt-in and omitted from serialized
    // policy while disabled; the sandbox config follows the reviewed setting.
    assert!(!settings.network);
    assert!(
        serde_json::to_value(&settings)
            .unwrap()
            .get("network")
            .is_none()
    );
    assert!(!sandbox_config(&settings).network);
    let networked: WorkspaceSettings =
        serde_json::from_value(json!({"enabled": true, "network": true})).unwrap();
    assert!(networked.network);
    assert!(sandbox_config(&networked).network);
    let mut policy = missing.clone();
    policy.workspace = Some(networked);
    assert_ne!(planner::policy_bytes(&policy).unwrap(), after);
}

#[test]
fn workspace_installs_and_refreshes_read_only_strategy_references() {
    let (dir, root, settings) = enabled_book();
    let reference = root.join("reference/strategies");
    for name in [
        "README.md",
        "BENCHMARK.md",
        "vwap_trend.luau",
        "vwap_trend.params.json",
        "minute_gap_fade.luau",
        "minute_gap_fade.params.json",
        "costs/nse-intraday.json",
    ] {
        let metadata = fs::metadata(reference.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(metadata.mode() & 0o777, 0o400, "{name}");
    }
    let path = "reference/strategies/vwap_trend.luau";
    let script = root.join(path);
    let shipped = fs::read(&script).unwrap();
    assert!(
        execute_scoped(
            dir.path(),
            &settings,
            WorkspaceScope::Decision,
            WorkspaceOp::Write {
                path: path.into(),
                text: "lane edit".into()
            }
        )
        .is_err()
    );

    fs::remove_file(&script).unwrap();
    fs::write(&script, b"outdated reference").unwrap();
    let result = execute_scoped(
        dir.path(),
        &settings,
        WorkspaceScope::Decision,
        WorkspaceOp::Read(path.into()),
    )
    .unwrap();
    assert_eq!(result["text"].as_str().unwrap().as_bytes(), shipped);
    assert_eq!(fs::metadata(&script).unwrap().mode() & 0o777, 0o400);
}

#[test]
fn workspace_run_allowlist_and_install_gate() {
    let (dir, _root, mut settings) = enabled_book();
    let book = dir.path();
    fs::create_dir_all(_root.join("tools")).unwrap();
    fs::write(
        _root.join("tools/rank.luau"),
        r#"function score(snapshot)
    local out = {}
    for _, row in snapshot.rows do
        if row.features.move_bps and row.features.move_bps > 0 then
            out[row.key] = row.features.move_bps
        end
    end
    return out
end
"#,
    )
    .unwrap();
    settings.run_allowlist = vec!["tools/rank.luau".into()];
    assert!(
        execute(
            book,
            &settings,
            WorkspaceOp::Run {
                script: "notes/day.md".into(),
                input: None,
                input_path: None,
            },
        )
        .is_err()
    );
    let params = json!({});
    let base = json!({
        "price": 500.0, "move_bps": 150.0, "market_relative_bps": 180.0,
        "traded_value": 50_000_000.0, "circuit_distance_bps": 800.0,
        "volatility_bps": 120.0, "range_position": 0.9,
        "best_bid": 499.9, "best_ask": 500.0,
        "best_bid_qty": 500.0, "best_ask_qty": 600.0,
        "spread_fraction": 0.0002, "book_imbalance": 0.2,
        "session_vwap": 495.0, "rel_volume_tod": 2.5,
        "minutes_since_open": 120.0
    });
    let mut hot = base.clone();
    hot["move_bps"] = 300.0.into();
    hot["market_relative_bps"] = 330.0.into();
    hot["session_vwap"] = 490.0.into();
    hot["rel_volume_tod"] = 3.0.into();
    let mut down = base.clone();
    down["move_bps"] = (-150.0).into();
    down["market_relative_bps"] = (-120.0).into();
    down["session_vwap"] = 505.0.into();
    let input = json!({
        "params": params,
        "GOOD": base,
        "HOT": hot,
        "DOWN": down
    });
    let scored = execute(
        book,
        &settings,
        parse_tool(
            "workspace_run",
            json!({"script":"tools/rank.luau", "input":input.to_string(), "input_path":null}),
        )
        .unwrap(),
    )
    .unwrap();
    fs::write(_root.join("data/input.json"), input.to_string()).unwrap();
    let path_scored = execute(
        book,
        &settings,
        parse_tool(
            "workspace_run",
            json!({
                "script":"tools/rank.luau", "input":null, "input_path":"data/input.json"
            }),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(path_scored["scores"], scored["scores"]);
    assert!(execute(book, &settings, parse_tool("workspace_run", json!({
        "script":"tools/rank.luau", "input":input.to_string(), "input_path":"data/input.json"
    })).unwrap()).is_err(), "inline and path inputs must not be combined");
    assert_eq!(scored["execution_authorized"], false);
    assert_eq!(scored["authority"], "advisory_scores_not_orders");
    let scores = scored["scores"].as_object().unwrap();
    assert!(scores["HOT"].as_f64().unwrap() > scores["GOOD"].as_f64().unwrap());
    assert!(!scores.contains_key("DOWN"));
    assert!(
        execute(
            book,
            &settings,
            WorkspaceOp::Install {
                name: "extra.py".into(),
                text: "print(1)\n".into(),
            },
        )
        .is_err()
    );
    let text = "print(1)\n";
    let mut allowed = settings.clone();
    allowed.install_allowlist = vec![InstallAllow {
        name: "extra.py".into(),
        sha256: digest(text.as_bytes()),
    }];
    let installed = execute(
        book,
        &allowed,
        WorkspaceOp::Install {
            name: "extra.py".into(),
            text: text.into(),
        },
    )
    .unwrap();
    assert_eq!(installed["path"], "tools/extra.py");
    allowed.install_allowlist[0].sha256 = "0".repeat(64);
    assert!(
        execute(
            book,
            &allowed,
            WorkspaceOp::Install {
                name: "extra.py".into(),
                text: text.into(),
            },
        )
        .is_err()
    );
}

#[test]
fn workspace_luau_ranker_records_source_hash_and_refuses_host_globals() {
    let (dir, _root, mut settings) = enabled_book();
    let book = dir.path();

    let script = "scratch/luau_ranker.luau";
    let source = r#"function score(snapshot)
    assert(snapshot.abi == "ranker_luau_v1")
    assert(snapshot.features["NSE_EQ|MISSING"] == nil)
    local out = {}
    for _, row in snapshot.rows do
        out[row.key] = row.features.move_bps * 2.0
    end
    return out
end
"#;
    execute_scoped(
        book,
        &settings,
        WorkspaceScope::ResearchSandbox,
        WorkspaceOp::Write {
            path: script.into(),
            text: source.into(),
        },
    )
    .unwrap();
    let input = json!({"NSE_EQ|A": {"move_bps": 12.0}});

    // Even if workspace.network is true, rankers run in the locked Luau worker
    // with no network or filesystem access and record their source hash.
    settings.network = true;
    let scored = execute_in_root(
        &test_root(book, &settings, WorkspaceScope::ResearchSandbox),
        &settings,
        WorkspaceScope::ResearchSandbox,
        WorkspaceOp::Run {
            script: script.into(),
            input: Some(input),
            input_path: None,
        },
    )
    .unwrap();
    assert_eq!(scored["scores"], json!({"NSE_EQ|A": 24.0}));
    assert_eq!(scored["source_sha256"], json!(digest(source.as_bytes())));

    // Forbidden host/OS globals and invalid outputs are refused cleanly.
    let probe_script = "scratch/net_probe.luau";
    execute_scoped(
        book,
        &settings,
        WorkspaceScope::ResearchSandbox,
        WorkspaceOp::Write {
            path: probe_script.into(),
            text: "function score(snapshot) return { ['NSE_EQ|A'] = os.time() } end\n".into(),
        },
    )
    .unwrap();
    assert_eq!(
        execute_in_root(
            &test_root(book, &settings, WorkspaceScope::ResearchSandbox),
            &settings,
            WorkspaceScope::ResearchSandbox,
            WorkspaceOp::Run {
                script: probe_script.into(),
                input: Some(json!({"NSE_EQ|A": {"move_bps": 1.0}})),
                input_path: None,
            },
        )
        .unwrap_err()
        .to_string(),
        "workspace_run_script_exit"
    );
}

mod research;

#[test]
fn a_read_takes_absolute_paths_inside_readable_roots_and_maps_a_miss() {
    let (dir, root, settings) = enabled_book();
    fs::write(root.join("notes").join("brief.md"), "brief").unwrap();
    // The shipped skills, reached through a symlinked install directory the
    // way `~/nivra-current` names a release.
    let install = tempfile::tempdir().unwrap();
    let skill = install
        .path()
        .join("release")
        .join("skills")
        .join("regime-check");
    fs::create_dir_all(&skill).unwrap();
    fs::write(skill.join("SKILL.md"), "skill body").unwrap();
    std::os::unix::fs::symlink(
        install.path().join("release"),
        install.path().join("current"),
    )
    .unwrap();
    let skills = install.path().join("current").join("skills");
    let workspace = WorkspaceRoot::book(dir.path(), &settings)
        .unwrap()
        .with_skills(Some(&skills));
    let read = |path: &str| {
        execute_in_root(
            &workspace,
            &settings,
            WorkspaceScope::Decision,
            WorkspaceOp::Read(path.to_owned()),
        )
    };
    let absolute = root.join("notes").join("brief.md");
    let note = read(absolute.to_str().unwrap()).unwrap();
    assert_eq!(
        (note["path"].as_str(), note["text"].as_str()),
        (Some("notes/brief.md"), Some("brief"))
    );
    let skill_md = skills.join("regime-check").join("SKILL.md");
    assert_eq!(
        read(skill_md.to_str().unwrap()).unwrap()["text"],
        "skill body"
    );
    // Outside every readable root, or not there: a miss the model can act on.
    let outside = install.path().join("release").join("other.md");
    fs::write(&outside, "private").unwrap();
    for path in [outside.to_str().unwrap(), "notes/missing.md"] {
        let error = read(path).unwrap_err();
        assert_eq!(
            crate::runtime::failure_code(error.as_ref()),
            "workspace_missing"
        );
    }
    let miss = read_miss(&workspace, "notes/missing.md");
    assert_eq!(miss["error"], "workspace_missing");
    assert_eq!(miss["readable_roots"].as_array().unwrap().len(), 2);
    assert_eq!(miss["nearest"]["path"], "notes");
    assert!(
        miss["nearest"]["entries"]
            .as_array()
            .unwrap()
            .contains(&json!("brief.md"))
    );
    let missing_skill = skills.join("regime-chek").join("SKILL.md");
    let miss = read_miss(&workspace, missing_skill.to_str().unwrap());
    assert!(
        miss["nearest"]["entries"]
            .as_array()
            .unwrap()
            .contains(&json!("regime-check/")),
        "{miss}"
    );
    assert!(read("../paper.sqlite").is_err());
}
