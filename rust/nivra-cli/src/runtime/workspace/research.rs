//! The persistent research workspace: one session-independent tree for
//! everything the models write. The strategy library stays the hash-pinned
//! authority for what may run; `strategies/<name>/` is its readable mirror
//! and the drafting area. Only `journal/<date>/` carries a date in its path.
use super::*;
use crate::runtime::strategy_library::reference;

/// The top-level directories `ensure` creates.
pub(super) const DIRS: &[&str] = &[
    "reference",
    "strategies",
    "experiments",
    "ideas",
    "findings",
    "notes",
    "journal",
    "skills",
    "skills-proposed",
    "scratch",
    "tools",
];

pub(super) const README: &str = r#"# Research workspace

This tree belongs to the pi research lane and persists across paper sessions.
The host rewrites this file on every start. Files here are drafts, notes and
host-written records. They are untrusted evidence, never prices, quotes,
fills or execution authority. The strategy library decides what may run.

The research lane works here with a shell, file tools and the internet. A
strategy submitted to `backtest` or run by the controller executes in a locked
sandbox without the network or anything installed here. Leave the paths marked
`host` alone: the host rewrites `skills/` and `reference/`.

| Path | Holds | Written by |
| --- | --- | --- |
| `reference/strategies/` | Shipped strategy sources, params, costs and benchmark notes | host, read-only |
| `strategies/<name>/STRATEGY.md` | Idea, regime fit, params and status (`draft`, `replayed`, `accepted`, `retired`, `fallback`) | research |
| `strategies/<name>/draft.luau`, `draft.json` | The working source and its params | research |
| `strategies/<name>/versions/<sha8>.luau`, `<sha8>.json` | Every source and params file the host backtested, named by content hash | host |
| `strategies/<name>/replays/<id>.json` | Replay and backtest reports | host |
| `strategies/<name>/live.md` | Live paper outcomes per session | host |
| `experiments/<campaign>/<n>/` | Overnight loop experiment specs and results | host |
| `ideas/`, `findings/` | Exports of research memory | host |
| `notes/<topic>.md` | Working notes; put the date inside, not in the path | research |
| `journal/<date>/` | Review, after-close report and lane summaries for one session | host |
| `skills-proposed/<name>/SKILL.md` | Learned procedures waiting for review | research |
| `skills/` | Reviewed procedures | host |
| `scratch/` | Probes and rankers (`scratch/<name>.luau`) | research |
| `tools/` | Virtual environments, packages and clones for exploration | research |

Experiments, verdicts and findings live in `../research.sqlite`; edits to a
draft never change a recorded result.
"#;

const MIGRATION_NOTE: &str = "notes/workspace-migration.md";

/// Create the tree, refresh the README, seed one document per configured
/// fallback and move a pre-tree layout. Every step converges, so a repeated
/// or interrupted call ends in the same tree.
pub(super) fn ensure(root: &Path, fallback: &[String]) -> Result<()> {
    for name in DIRS {
        ensure_private_dir(root, &root.join(name))?;
    }
    write_if_changed(root, &root.join("README.md"), README.as_bytes())?;
    for name in fallback {
        seed_fallback(root, name)?;
    }
    migrate(root)
}

/// A strategy folder name: 1 to 64 ASCII letters, digits, `_` or `-`.
pub(crate) fn strategy_name_ok(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn regular(path: &Path) -> Option<Vec<u8>> {
    let meta = fs::symlink_metadata(path).ok()?;
    (meta.is_file() && !meta.file_type().is_symlink())
        .then(|| fs::read(path).ok())
        .flatten()
}

fn write_if_changed(root: &Path, path: &Path, bytes: &[u8]) -> Result<()> {
    if regular(path).is_some_and(|existing| existing == bytes) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        ensure_private_dir(root, parent)?;
    }
    atomic_write_private(root, path, bytes, 0o600)
}

fn pretty(value: &Value) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// The source and params a strategy ran with, by content hash.
pub(crate) struct Version {
    pub source_sha8: String,
    pub params_sha8: Option<String>,
}

/// Open a strategy folder: `replays/`, empty until a report lands, and
/// `versions/<sha8>.luau` with `versions/<sha8>.json`. Versions are
/// content-addressed, so an existing file already holds the same bytes.
fn write_version(
    root: &Path,
    name: &str,
    source: &[u8],
    params: Option<&Value>,
) -> Result<Version> {
    let folder = root.join("strategies").join(name);
    ensure_private_dir(root, &folder.join("replays"))?;
    let dir = folder.join("versions");
    ensure_private_dir(root, &dir)?;
    let source_sha8 = digest(source)[..8].to_owned();
    write_if_missing(root, &dir.join(format!("{source_sha8}.luau")), source)?;
    let params_sha8 = match params {
        Some(params) => {
            let bytes = pretty(params)?;
            let sha8 = digest(&bytes)[..8].to_owned();
            write_if_missing(root, &dir.join(format!("{sha8}.json")), &bytes)?;
            Some(sha8)
        }
        None => None,
    };
    Ok(Version {
        source_sha8,
        params_sha8,
    })
}

fn seed_fallback(root: &Path, name: &str) -> Result<()> {
    let Some(action) = reference::action(name) else {
        return Err("workspace_fallback_unknown".into());
    };
    let version = write_version(root, name, action.source, Some(&action.params))?;
    let doc = fallback_doc(name, &version, &action.params)?;
    write_if_missing(
        root,
        &root.join("strategies").join(name).join("STRATEGY.md"),
        doc.as_bytes(),
    )
}

fn reference_text(path: &str) -> String {
    reference::FILES
        .iter()
        .find(|(p, _)| *p == path)
        .map(|(_, bytes)| String::from_utf8_lossy(bytes).into_owned())
        .unwrap_or_default()
}

/// The STRATEGY.md of a shipped fallback, from its README row, its params
/// and the benchmark lines that name it.
fn fallback_doc(name: &str, version: &Version, params: &Value) -> Result<String> {
    let tag = format!("`{name}`");
    let readme = reference_text("README.md");
    // Columns: name, idea, key params, should work, should not work.
    let row: Vec<&str> = readme
        .lines()
        .find(|line| line.starts_with(&format!("| {tag} |")))
        .map(|line| line.trim_matches('|').split(" | ").map(str::trim).collect())
        .unwrap_or_default();
    let cell = |i: usize| row.get(i).copied().unwrap_or("Not documented.");
    let benchmark_text = reference_text("BENCHMARK.md");
    let benchmark: Vec<&str> = benchmark_text
        .lines()
        .filter(|line| line.contains(&tag))
        .take(20)
        .collect();
    let benchmark = if benchmark.is_empty() {
        "No benchmark lines name this strategy.".to_owned()
    } else {
        benchmark.join("\n")
    };
    let params_text = String::from_utf8(pretty(params)?).map_err(|_| "workspace_seed_failed")?;
    let params_file = version
        .params_sha8
        .as_deref()
        .map_or_else(String::new, |sha| {
            format!(" with params `versions/{sha}.json`")
        });
    Ok(format!(
        "# {name}\n\nStatus: fallback\n\nShipped reference strategy. The paper controller \
runs it, labelled as a fallback, while no accepted strategy can run \
(`strategy_execution.fallback`). Source: `versions/{source}.luau`{params_file}, the same \
bytes as `reference/strategies/{name}.luau`.\n\n## Idea\n\n{idea}\n\n## Regime fit\n\n\
- Should work: {works}\n- Should not work: {fails}\n\n## Params\n\n```json\n{params_text}```\n\n\
## Benchmark notes\n\n{benchmark}\n\n## Replays and live outcomes\n\nThe host writes replay \
reports to `replays/` and live paper outcomes per session to `live.md`.\n",
        source = version.source_sha8,
        idea = cell(1),
        works = cell(3),
        fails = cell(4),
    ))
}

/// Move the pre-tree `scripts/` and `params/` into the tree once. Strategy
/// sources (`on_observation` or `on_bars`) become `strategies/<stem>/draft.luau`
/// with a hashed version; their params become `draft.json`; everything else
/// goes to `scratch/`. Each move is listed in `notes/workspace-migration.md`.
fn migrate(root: &Path) -> Result<()> {
    let mut moved = Vec::new();
    for legacy in ["scripts", "params"] {
        let dir = root.join(legacy);
        match fs::symlink_metadata(&dir) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
            _ => continue,
        }
        let mut files: Vec<(String, PathBuf)> = fs::read_dir(&dir)
            .map_err(|_| "workspace_migration_failed")?
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| Some((entry.file_name().into_string().ok()?, entry.path())))
            .collect();
        files.sort();
        for (name, path) in files {
            let Some(bytes) = regular(&path) else {
                continue;
            };
            if !component_ok(&name) || name.starts_with(".tmp-") {
                continue;
            }
            let dest = destination(root, legacy, &name, &bytes)?;
            let placed = place(root, &path, dest, &bytes)?;
            moved.push(format!(
                "- `{legacy}/{name}` -> `{}`",
                placed.strip_prefix(root).unwrap_or(&placed).display()
            ));
        }
        let empty = fs::read_dir(&dir)
            .map_err(|_| "workspace_migration_failed")?
            .next()
            .is_none();
        if empty {
            fs::remove_dir(&dir).map_err(|_| "workspace_migration_failed")?;
        }
    }
    if moved.is_empty() {
        return Ok(());
    }
    let note = root.join(MIGRATION_NOTE);
    let mut text = regular(&note)
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_else(|| {
            "# Workspace migration\n\nThe host moved these files from the old flat layout \
into the research tree. Nothing was deleted.\n"
                .to_owned()
        });
    text.push('\n');
    text.push_str(&moved.join("\n"));
    text.push('\n');
    write_if_changed(root, &note, text.as_bytes())
}

fn strategy_source(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    text.contains("function on_observation(") || text.contains("function on_bars(")
}

fn destination(root: &Path, legacy: &str, name: &str, bytes: &[u8]) -> Result<PathBuf> {
    let strategies = root.join("strategies");
    if let Some(stem) = name.strip_suffix(".luau")
        && legacy == "scripts"
        && strategy_name_ok(stem)
        && strategy_source(bytes)
    {
        write_version(root, stem, bytes, None)?;
        return Ok(strategies.join(stem).join("draft.luau"));
    }
    let stem = name
        .strip_suffix(".params.json")
        .or_else(|| name.strip_suffix(".json"));
    if let Some(stem) = stem
        && strategy_name_ok(stem)
        && strategies.join(stem).join("draft.luau").exists()
    {
        return Ok(strategies.join(stem).join("draft.json"));
    }
    Ok(root.join("scratch").join(name))
}

/// Rename `from` to `dest`, or to `<stem>-<sha8>.<ext>` when `dest` holds
/// other bytes. A destination with the same bytes only drops the source.
fn place(root: &Path, from: &Path, dest: PathBuf, bytes: &[u8]) -> Result<PathBuf> {
    let dest = match regular(&dest) {
        Some(existing) if existing == bytes => {
            fs::remove_file(from).map_err(|_| "workspace_migration_failed")?;
            return Ok(dest);
        }
        Some(_) => {
            let file = dest.file_name().and_then(|n| n.to_str()).unwrap_or("moved");
            let (stem, ext) = file.split_once('.').unwrap_or((file, "txt"));
            dest.with_file_name(format!("{stem}-{}.{ext}", &digest(bytes)[..8]))
        }
        None => dest,
    };
    if let Some(parent) = dest.parent() {
        ensure_private_dir(root, parent)?;
    }
    refuse_symlink(&dest)?;
    fs::rename(from, &dest).map_err(|_| "workspace_migration_failed")?;
    Ok(dest)
}

/// The tree a host write lands in.
fn host_tree(root: &WorkspaceRoot) -> Result<PathBuf> {
    ensure_tree(root)?;
    Ok(root.root.clone())
}

fn host_write(root: &Path, rel: &Path, bytes: &[u8]) -> Result<String> {
    let dest = root.join(rel);
    if let Some(parent) = dest.parent() {
        ensure_private_dir(root, parent)?;
    }
    atomic_write_private(root, &dest, bytes, 0o600)?;
    Ok(rel_display(rel))
}

/// Open the folder of a strategy that is about to be backtested and keep the
/// version it runs with.
pub(crate) fn keep_version(
    root: &WorkspaceRoot,
    strategy: &str,
    source: &[u8],
    params: &Value,
) -> Result<Version> {
    if !root.research || !strategy_name_ok(strategy) {
        return Err("workspace_strategy_name_invalid".into());
    }
    write_version(&host_tree(root)?, strategy, source, Some(params))
}

/// What a backtest answer's `workspace` says: the report's path, null when
/// there is no report, or why the write failed. The mirror never changes the
/// result itself.
pub(crate) fn mirrored(written: Result<Option<String>>) -> Value {
    match written {
        Ok(path) => json!({"path":path}),
        Err(error) => json!({"error":crate::runtime::failure_code(error.as_ref())}),
    }
}

/// A finished backtest of one strategy, as the host saw it.
pub(crate) struct Replay<'a> {
    pub strategy: &'a str,
    pub source: &'a [u8],
    pub params: &'a Value,
    /// The tool's answer: a completed quote-tape report or a queued bar job.
    pub result: &'a Value,
}

/// Keep the version and, for a completed replay or an admitted bar job, the report
/// under `strategies/<name>/replays/`. A bar job's file is named for its task
/// so `record_bar_result` can replace it when the job finishes. Returns the
/// replay path, or `None` when the backtest never started.
pub(crate) fn record_replay(root: &WorkspaceRoot, replay: &Replay<'_>) -> Result<Option<String>> {
    let version = keep_version(root, replay.strategy, replay.source, replay.params)?;
    let id = match replay.result["status"].as_str() {
        Some("completed") => replay.result["report_sha256"]
            .as_str()
            .map(|sha| sha.chars().take(12).collect::<String>()),
        Some("not_dispatched") | None => None,
        // An admitted bar job: its report arrives through `record_bar_result`.
        Some(_) => replay.result["task_id"]
            .as_str()
            .map(|task| bar_file_id(task, replay.result["revision"].as_u64().unwrap_or(0))),
    };
    let Some(id) = id else {
        return Ok(None);
    };
    let mut record = replay.result.clone();
    record["strategy"] = json!(replay.strategy);
    record["source_version"] = json!(format!("versions/{}.luau", version.source_sha8));
    record["params_version"] = json!(
        version
            .params_sha8
            .map(|sha| format!("versions/{sha}.json"))
    );
    let rel = PathBuf::from("strategies")
        .join(replay.strategy)
        .join("replays")
        .join(format!("{id}.json"));
    host_write(root.path(), &rel, &pretty(&record)?).map(Some)
}

fn bar_file_id(task_id: &str, revision: u64) -> String {
    format!("bars-{}-r{revision}", &digest(task_id.as_bytes())[..12])
}

/// Replace a queued bar job's replay file with its finished report. A job
/// that no strategy folder recorded is left alone.
pub(crate) fn record_bar_result(
    root: &WorkspaceRoot,
    task_id: &str,
    revision: u32,
    result: &Value,
) -> Result<Option<String>> {
    let tree = host_tree(root)?;
    let file = format!("{}.json", bar_file_id(task_id, u64::from(revision)));
    let mut names: Vec<String> = fs::read_dir(tree.join("strategies"))
        .map_err(|_| "workspace_list_failed")?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| strategy_name_ok(name))
        .collect();
    names.sort();
    for name in names {
        let rel = PathBuf::from("strategies")
            .join(&name)
            .join("replays")
            .join(&file);
        let Some(bytes) = regular(&tree.join(&rel)) else {
            continue;
        };
        let mut record: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
        record["result"] = result.clone();
        return host_write(&tree, &rel, &pretty(&record)?).map(Some);
    }
    Ok(None)
}

/// Write one session's review or after-close text to `journal/<date>/`.
pub(crate) fn record_journal(
    root: &WorkspaceRoot,
    session: chrono::NaiveDate,
    file: &str,
    text: &str,
) -> Result<String> {
    if !component_ok(file) {
        return Err("workspace_path_invalid".into());
    }
    let tree = host_tree(root)?;
    let rel = PathBuf::from("journal")
        .join(session.to_string())
        .join(file);
    host_write(&tree, &rel, text.as_bytes())
}

/// Write one file of an overnight experiment to `experiments/<campaign>/<n>/`.
pub(crate) fn record_experiment(
    root: &WorkspaceRoot,
    campaign: &str,
    ordinal: u32,
    file: &str,
    bytes: &[u8],
) -> Result<String> {
    if !strategy_name_ok(campaign) || !component_ok(file) {
        return Err("workspace_path_invalid".into());
    }
    let tree = host_tree(root)?;
    let rel = PathBuf::from("experiments")
        .join(campaign)
        .join(format!("{ordinal:04}"))
        .join(file);
    if regular(&tree.join(&rel)).is_some_and(|existing| existing == bytes) {
        return Ok(rel_display(&rel));
    }
    host_write(&tree, &rel, bytes)
}
