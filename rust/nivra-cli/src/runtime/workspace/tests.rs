use super::super::planner::{self, PlannerConfig};
use super::*;
use serde_json::json;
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
    for retired in ["workspace_run", "workspace_install"] {
        assert!(parse_tool(retired, json!({})).is_err(), "{retired}");
    }
    let (dir, root, settings) = enabled_book();
    assert!(!root.join("scanner").exists());
    for name in ["README.md", "notes", "skills", "data", "reports", "journal"] {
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
