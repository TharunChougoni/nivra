//! The research workspace tree: layout, fallback seeding, migration, the
//! research write policy and the host's report mirrors.
use super::super::research::{self as tree, Replay};
use super::*;

fn research_book(fallback: &[&str]) -> (tempfile::TempDir, WorkspaceRoot, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = test_research_root(dir.path(), fallback);
    let path = ensure(&root, &settings()).unwrap();
    (dir, root, path)
}

/// Every file under `root`, relative, with its bytes.
fn snapshot(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let rel = path.strip_prefix(root).unwrap().display().to_string();
                files.push((rel, fs::read(&path).unwrap()));
            }
        }
    }
    files.sort();
    files
}

fn write_as(root: &WorkspaceRoot, scope: WorkspaceScope, path: &str) -> Result<Value> {
    execute_scoped_with_env(
        root,
        &settings(),
        scope,
        None,
        WorkspaceOp::Write {
            path: path.into(),
            text: "x\n".into(),
        },
    )
}

#[test]
fn research_tree_seeds_fallback_strategies_and_converges() {
    let (_dir, root, path) = research_book(&["bollinger_reversion", "vwap_trend"]);
    for name in tree::DIRS {
        assert!(path.join(name).is_dir(), "{name}");
    }
    assert!(!path.join("scripts").exists() && !path.join("params").exists());
    let readme = fs::read_to_string(path.join("README.md")).unwrap();
    assert!(readme.contains("strategies/<name>/STRATEGY.md") && readme.contains("journal/<date>/"));

    let source = crate::runtime::strategy_library::reference::action("bollinger_reversion")
        .unwrap()
        .source;
    let folder = path.join("strategies/bollinger_reversion");
    let doc = fs::read_to_string(folder.join("STRATEGY.md")).unwrap();
    assert!(doc.contains("Status: fallback"), "{doc}");
    assert!(
        doc.contains("Should work:") && doc.contains("band_z"),
        "{doc}"
    );
    let version = folder.join(format!("versions/{}.luau", &digest(source)[..8]));
    assert_eq!(fs::read(version).unwrap(), source);
    // A strategy with no report yet lists an empty folder, not a missing one.
    let replays = execute_scoped_with_env(
        &root,
        &settings(),
        WorkspaceScope::ResearchSandbox,
        None,
        WorkspaceOp::List(Some("strategies/vwap_trend/replays".into())),
    )
    .unwrap();
    assert_eq!(replays["entries"], json!([]));
    let params: Vec<_> = fs::read_dir(folder.join("versions"))
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|x| x == "json")
        })
        .collect();
    assert_eq!(params.len(), 1);
    assert!(path.join("strategies/vwap_trend/STRATEGY.md").is_file());
    assert!(!path.join("strategies/opening_range_breakout").exists());

    // A research edit survives; a stale README is rewritten; nothing else moves.
    fs::write(folder.join("STRATEGY.md"), "Status: retired\n").unwrap();
    fs::write(path.join("README.md"), "stale").unwrap();
    let before = snapshot(&path);
    ensure(&root, &settings()).unwrap();
    let after = snapshot(&path);
    assert_eq!(
        fs::read_to_string(folder.join("STRATEGY.md")).unwrap(),
        "Status: retired\n"
    );
    assert_eq!(fs::read_to_string(path.join("README.md")).unwrap(), readme);
    assert_eq!(before.len(), after.len());

    let unknown = test_research_root(_dir.path(), &["no_such_strategy"]);
    assert_eq!(
        ensure(&unknown, &settings()).unwrap_err().to_string(),
        "workspace_fallback_unknown"
    );
}

#[test]
fn research_tree_moves_the_flat_layout_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = test_research_root(dir.path(), &[]);
    let path = root.path().to_path_buf();
    fs::create_dir_all(path.join("scripts")).unwrap();
    fs::create_dir_all(path.join("params")).unwrap();
    fs::create_dir_all(path.join("notes")).unwrap();
    let strategy = "function on_observation(obs)\n    return {}\nend\n";
    fs::write(path.join("scripts/gap_fade.luau"), strategy).unwrap();
    fs::write(path.join("scripts/probe.luau"), "return 1\n").unwrap();
    fs::write(path.join("params/gap_fade.json"), "{\"k\":1}").unwrap();
    fs::write(path.join("params/loose.json"), "{}").unwrap();
    fs::write(path.join("notes/keep.md"), "note\n").unwrap();
    for sub in ["", "/research", "/research/workspace"] {
        let mut perms = fs::metadata(format!("{}/sessions{sub}", dir.path().display()))
            .unwrap()
            .permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o700);
        fs::set_permissions(format!("{}/sessions{sub}", dir.path().display()), perms).unwrap();
    }
    for sub in ["scripts", "params", "notes"] {
        let mut perms = fs::metadata(path.join(sub)).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o700);
        fs::set_permissions(path.join(sub), perms).unwrap();
    }
    ensure(&root, &settings()).unwrap();

    assert_eq!(
        fs::read_to_string(path.join("strategies/gap_fade/draft.luau")).unwrap(),
        strategy
    );
    let version = format!(
        "strategies/gap_fade/versions/{}.luau",
        &digest(strategy.as_bytes())[..8]
    );
    assert!(path.join(version).is_file());
    assert_eq!(
        fs::read_to_string(path.join("strategies/gap_fade/draft.json")).unwrap(),
        "{\"k\":1}"
    );
    assert!(path.join("scratch/probe.luau").is_file());
    assert!(path.join("scratch/loose.json").is_file());
    assert!(path.join("notes/keep.md").is_file());
    assert!(!path.join("scripts").exists() && !path.join("params").exists());
    let note = fs::read_to_string(path.join("notes/workspace-migration.md")).unwrap();
    assert!(
        note.contains("`scripts/gap_fade.luau` -> `strategies/gap_fade/draft.luau`"),
        "{note}"
    );
    assert!(
        note.contains("`scripts/probe.luau` -> `scratch/probe.luau`"),
        "{note}"
    );

    let before = snapshot(&path);
    ensure(&root, &settings()).unwrap();
    assert_eq!(snapshot(&path), before);
}

#[test]
fn research_writes_drafts_and_notes_but_not_host_records() {
    let (_dir, root, _path) = research_book(&["bollinger_reversion"]);
    use WorkspaceScope::{Research, ResearchSandbox};
    for path in [
        "notes/gap-fade.md",
        "strategies/gap_fade/STRATEGY.md",
        "strategies/gap_fade/draft.json",
        "scratch/probe.json",
        "skills-proposed/fold-check/SKILL.md",
    ] {
        assert!(write_as(&root, Research, path).is_ok(), "{path}");
    }
    assert!(write_as(&root, Research, "strategies/gap_fade/draft.luau").is_err());
    assert!(write_as(&root, ResearchSandbox, "strategies/gap_fade/draft.luau").is_ok());
    assert!(write_as(&root, ResearchSandbox, "scratch/rank.luau").is_ok());
    assert!(write_as(&root, ResearchSandbox, "scratch/rank.py").is_ok());
    for path in [
        "README.md",
        "reference/strategies/bollinger_reversion.luau",
        "strategies/bollinger_reversion/versions/x.luau",
        "strategies/bollinger_reversion/replays/x.json",
        "strategies/bollinger_reversion/live.md",
        "experiments/bars-v2/0001/experiment.json",
        "journal/2026-11-30/review.md",
        "ideas/1.json",
        "findings/1.json",
        "skills/fold-check/SKILL.md",
        "scripts/old.luau",
    ] {
        assert_eq!(
            write_as(&root, ResearchSandbox, path)
                .unwrap_err()
                .to_string(),
            "workspace_write_refused",
            "{path}"
        );
    }
}

#[test]
fn host_mirrors_replays_journal_and_experiments() {
    let (_dir, root, path) = research_book(&[]);
    let source = b"function on_observation(obs)\n    return {}\nend\n";
    let params = json!({"band_z":"2"});
    let completed = json!({"status":"completed","report_sha256":"abcdef0123456789abcdef","summary":{"net_pnl":"1"}});
    let written = tree::record_replay(
        &root,
        &Replay {
            strategy: "gap_fade",
            source,
            params: &params,
            result: &completed,
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(written, "strategies/gap_fade/replays/abcdef012345.json");
    let report: Value = serde_json::from_slice(&fs::read(path.join(&written)).unwrap()).unwrap();
    assert_eq!(report["summary"]["net_pnl"], "1");
    let source_version = report["source_version"].as_str().unwrap();
    assert_eq!(
        fs::read(path.join("strategies/gap_fade").join(source_version)).unwrap(),
        source
    );
    let params_version = report["params_version"].as_str().unwrap();
    let kept: Value = serde_json::from_slice(
        &fs::read(path.join("strategies/gap_fade").join(params_version)).unwrap(),
    )
    .unwrap();
    assert_eq!(kept, params);

    // A refused backtest keeps the version but writes no report.
    let refused = json!({"status":"not_dispatched","reason":"candidate_windows_invalid"});
    let replay = Replay {
        strategy: "gap_fade",
        source,
        params: &params,
        result: &refused,
    };
    assert_eq!(tree::record_replay(&root, &replay).unwrap(), None);
    let bad = Replay {
        strategy: "../x",
        ..replay
    };
    assert!(tree::record_replay(&root, &bad).is_err());

    // A queued bar job gets a file the finished report replaces.
    let queued = json!({"status":"pending","task_id":"task-1","revision":1});
    let queued_path = tree::record_replay(
        &root,
        &Replay {
            strategy: "gap_fade",
            source,
            params: &params,
            result: &queued,
        },
    )
    .unwrap()
    .unwrap();
    let verified = json!({"result_status":"verified","report_sha256":"r"});
    let replaced = tree::record_bar_result(&root, "task-1", 1, &verified).unwrap();
    assert_eq!(replaced.as_deref(), Some(queued_path.as_str()));
    let record: Value =
        serde_json::from_slice(&fs::read(path.join(&queued_path)).unwrap()).unwrap();
    assert_eq!(record["result"]["result_status"], "verified");
    assert_eq!(
        tree::record_bar_result(&root, "task-2", 1, &verified).unwrap(),
        None
    );

    let session = chrono::NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();
    let journal = tree::record_journal(&root, session, "review.md", "Quiet day.\n").unwrap();
    assert_eq!(journal, "journal/2026-11-30/review.md");
    assert_eq!(
        fs::read_to_string(path.join(journal)).unwrap(),
        "Quiet day.\n"
    );
    assert!(tree::record_journal(&root, session, "../x.md", "x").is_err());

    let spec = tree::record_experiment(&root, "bars-v2", 3, "experiment.json", b"{}\n").unwrap();
    assert_eq!(spec, "experiments/bars-v2/0003/experiment.json");
    assert!(path.join(spec).is_file());
}
