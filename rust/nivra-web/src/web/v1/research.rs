//! `GET /api/v1/research` and `/api/v1/research/files`: what the research
//! lane did and wrote, read only. The record comes from `research.sqlite`
//! opened read only, and the `lineage` block follows each idea to its status:
//! the campaign's trials and holdout metadata, the experiments' attempts and
//! frozen digests, registrations, shadow windows, selections and the newest
//! diagnostic comparisons as metadata. The workspace view lists directories
//! and returns text files under `<sessions>/research/workspace`, never
//! following a link.
use super::journal;
use super::ops::{AGENT_FILES, AGENT_JOURNAL_MAX_BYTES, agent_turn_row, trigger_row};
use super::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::{Arc, OnceLock, RwLock};

type FileStamp = Option<(u64, u64, u128)>;
type ResearchCacheKey = (PathBuf, [FileStamp; 5], bool);
type ResearchCacheEntry = (ResearchCacheKey, Arc<CachedReply>);

static RESEARCH_CACHE: OnceLock<RwLock<Option<ResearchCacheEntry>>> = OnceLock::new();

fn research_cache_key(session_root: &Path, research: Option<&Path>) -> (ResearchCacheKey, bool) {
    let agent_dir = session_root.join("model").join("agent");
    let workspace = research
        .map(|root| root.join("workspace"))
        .is_some_and(|path| std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()));
    let stamps = [
        file_stamp(&agent_dir.join(AGENT_FILES[0])),
        file_stamp(&agent_dir.join(AGENT_FILES[1])),
        research.and_then(|root| file_stamp(&root.join("research.sqlite"))),
        research.and_then(|root| file_stamp(&root.join("research.sqlite-wal"))),
        session_root
            .parent()
            .and_then(|p| file_stamp(&p.join("strategy-comparison-jobs"))),
    ];
    ((session_root.to_path_buf(), stamps, workspace), workspace)
}

/// Research turns and trigger journal rows one read returns, newest first.
const MAX_TURNS: usize = 50;
const MAX_TRIGGERS: usize = 100;
/// Ideas one read returns, each with up to four experiments and findings.
const MAX_IDEAS: usize = 30;
/// Diagnostic comparisons one read returns, newest first.
const MAX_COMPARISONS: usize = 10;
const MAX_ENTRIES: usize = 500;
const MAX_FILE_BYTES: u64 = 512 * 1024;
const TEXT_EXTENSIONS: [&str; 10] = [
    "md", "txt", "json", "luau", "py", "csv", "yaml", "yml", "toml", "ndjson",
];

/// The research root beside the session directories.
fn research_root(session_root: &Path) -> Option<PathBuf> {
    Some(session_root.parent()?.join("research"))
}

pub(super) fn research(head: &str, root: Option<&Path>) -> Response {
    let Some(session_root) = root else {
        return error("503 Service Unavailable", "session_unavailable");
    };
    let research = research_root(session_root);
    let (cache_key, workspace) = research_cache_key(session_root, research.as_deref());
    let slot = RESEARCH_CACHE.get_or_init(|| RwLock::new(None));
    if let Ok(guard) = slot.read()
        && let Some((key, cached)) = guard.as_ref()
        && *key == cache_key
    {
        return cached.respond(head);
    }
    let dir = session_root.join("model").join("agent");
    let read = journal::with_journals(
        [
            (dir.join(AGENT_FILES[0]), agent_turn_row as journal::Project),
            (dir.join(AGENT_FILES[1]), trigger_row),
        ],
        AGENT_JOURNAL_MAX_BYTES,
        |[turns, triggers]| {
            let turns: Vec<Value> = turns
                .rows()
                .rev()
                .filter(|row| row["lane"] == "research")
                .take(MAX_TURNS)
                .cloned()
                .collect();
            let triggers: Vec<Value> = triggers.rows().rev().take(MAX_TRIGGERS).cloned().collect();
            (turns, triggers)
        },
    );
    let Ok((turns, triggers)) = read else {
        return error("503 Service Unavailable", "agent_journal_unavailable");
    };
    let research_dir = research.as_deref();
    let record = research_dir
        .ok_or("research_store_unavailable")
        .and_then(|root| {
            use nivra_store::research_v3::{ArenaStore, IdeaStatus};
            let store = nivra_store::research_memory::Store::open_read_only(root)
                .map_err(|error| error.0)?;
            let findings = store
                .findings(&nivra_store::research_memory::FindingQuery {
                    limit: MAX_IDEAS,
                    ..Default::default()
                })
                .map_err(|error| error.0)?;
            let arenas = ArenaStore::read_only(store.into_connection());
            let ideas: Vec<Value> = arenas
                .ideas(
                    None,
                    &[
                        IdeaStatus::Open,
                        IdeaStatus::Testing,
                        IdeaStatus::Promising,
                        IdeaStatus::Exhausted,
                        IdeaStatus::Blocked,
                    ],
                )
                .map_err(|error| error.0)?
                .into_iter()
                .rev()
                .take(MAX_IDEAS)
                .map(|(id, i)| {
                    json!({"id":id,"arena":i.arena,"move":i.move_kind,"path":i.path,
                        "hypothesis":i.hypothesis,"falsifier":i.falsifier,"status":i.status,
                        "note":i.note,"night":i.night_id,"created_ms":i.created_ms})
                })
                .collect();
            let events = arenas.events(None, 80).map_err(|error| error.0)?;
            let promotions: Vec<Value> = arenas
                .promotions()
                .map_err(|error| error.0)?
                .into_iter()
                .map(|p| {
                    json!({"candidate_id":p.candidate_id,"arena":p.arena,"strategy_id":p.strategy_id,
                        "state":p.state,"reason":p.reason,"since_ms":p.since_ms})
                })
                .collect();
            let arena_rows = arenas.dashboard_arenas().map_err(|error| error.0)?;
            let plan = arenas.dashboard_latest_plan().map_err(|error| error.0)?;
            Ok((
                json!({"findings":findings,"ideas":ideas,"events":events}),
                json!({"promotions":promotions}),
                json!(arena_rows),
                json!(plan),
            ))
        });
    let (memory, mut lineage, arenas, plan) = match record {
        Ok((memory, lineage, arenas, plan)) => (memory, lineage, arenas, plan),
        Err(reason) => (
            json!({"unavailable":true,"reason":reason}),
            json!({"unavailable":true,"reason":reason}),
            json!([]),
            Value::Null,
        ),
    };
    lineage["comparisons"] = json!(comparisons(session_root));
    let cached = Arc::new(CachedReply::from_value(
        json!({"v":1,"turns":turns,"triggers":triggers,"memory":memory,
            "lineage":lineage,"arenas":arenas,"plan":plan,
            "workspace":{"available":workspace},"execution_authorized":false}),
    ));
    if let Ok(mut guard) = slot.write() {
        *guard = Some((cache_key, Arc::clone(&cached)));
    }
    cached.respond(head)
}

#[derive(Deserialize, Serialize)]
struct ComparisonActivity {
    task_id: String,
    status: String,
    submitted_ms: i64,
    requested_by: ComparisonRequester,
}

#[derive(Deserialize, Serialize)]
struct ComparisonRequester {
    session: NaiveDate,
    lane: String,
}

// The result is absent here because the research harness rechecks protected
// dates before releasing it, even for a comparison that already finished.
fn comparisons(session_root: &Path) -> Vec<ComparisonActivity> {
    let Some(sessions) = session_root.parent() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(sessions.join("strategy-comparison-jobs")) else {
        return Vec::new();
    };
    let mut rows = BTreeMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            .filter(|id| id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        else {
            continue;
        };
        let Ok(bytes) = crate::read_bounded(&entry.path(), 32 * 1024 * 1024) else {
            continue;
        };
        let Ok(row) = serde_json::from_slice::<ComparisonActivity>(&bytes) else {
            continue;
        };
        if row.task_id != format!("compare-{id}") {
            continue;
        }
        rows.insert((row.submitted_ms, row.task_id.clone()), row);
        if rows.len() > MAX_COMPARISONS {
            rows.pop_first();
        }
    }
    rows.into_values().rev().collect()
}

/// The relative path's segments, or why it is refused. Hidden names and
/// parent steps never resolve.
fn segments(path: &str) -> std::result::Result<Vec<&str>, &'static str> {
    if path.len() > 512 {
        return Err("research_path_invalid");
    }
    let path = path.trim_matches('/');
    if path.is_empty() {
        return Ok(Vec::new());
    }
    let parts: Vec<&str> = path.split('/').collect();
    if parts.iter().any(|part| {
        part.is_empty()
            || part.starts_with('.')
            || part.len() > 128
            || part.contains('\\')
            || part.chars().any(char::is_control)
    }) {
        return Err("research_path_invalid");
    }
    Ok(parts)
}

/// Resolve `path` under `root` one component at a time, refusing links.
fn resolve(
    root: &Path,
    path: &str,
) -> std::result::Result<(PathBuf, std::fs::Metadata), &'static str> {
    let mut at = root.to_path_buf();
    let mut meta = std::fs::symlink_metadata(&at).map_err(|_| "research_workspace_unavailable")?;
    if !meta.is_dir() {
        return Err("research_workspace_unavailable");
    }
    for part in segments(path)? {
        at.push(part);
        meta = std::fs::symlink_metadata(&at).map_err(|_| "research_path_not_found")?;
        if meta.file_type().is_symlink() {
            return Err("research_path_not_found");
        }
    }
    Ok((at, meta))
}

fn listing(dir: &Path, rel: &str) -> std::result::Result<Value, &'static str> {
    let mut entries: Vec<Value> = Vec::new();
    let mut more = false;
    for entry in std::fs::read_dir(dir).map_err(|_| "research_path_unreadable")? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|name| !name.starts_with('.')) else {
            continue;
        };
        let Ok(meta) = entry.metadata() else { continue };
        let kind = if meta.is_dir() {
            "dir"
        } else if meta.is_file() {
            "file"
        } else {
            continue;
        };
        if entries.len() == MAX_ENTRIES {
            more = true;
            break;
        }
        let modified = meta
            .modified()
            .ok()
            .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|at| at.as_millis() as u64);
        entries.push(
            json!({"name":name,"kind":kind,"bytes":meta.is_file().then_some(meta.len()),
            "modified_ms":modified}),
        );
    }
    entries.sort_by(|a, b| {
        (a["kind"] != "dir", a["name"].as_str()).cmp(&(b["kind"] != "dir", b["name"].as_str()))
    });
    Ok(json!({"path":rel,"kind":"dir","entries":entries,"truncated":more}))
}

fn text_file(path: &Path, rel: &str, len: u64) -> std::result::Result<Value, &'static str> {
    let text_like = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| TEXT_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()));
    if !text_like {
        return Ok(
            json!({"path":rel,"kind":"file","bytes":len,"text":null,"reason":"research_file_not_text"}),
        );
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| "research_path_unreadable")?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|_| "research_path_unreadable")?;
    let truncated = len > MAX_FILE_BYTES;
    let text = match std::str::from_utf8(&bytes) {
        Ok(valid) => valid.to_owned(),
        Err(err) if truncated && err.error_len().is_none() => {
            // Only cut back an incomplete multi-byte UTF-8 sequence split at
            // the 512 KiB boundary; genuine invalid UTF-8 is rejected.
            bytes.truncate(err.valid_up_to());
            String::from_utf8(bytes).map_err(|_| "research_path_unreadable")?
        }
        Err(_) => {
            return Ok(
                json!({"path":rel,"kind":"file","bytes":len,"text":null,"reason":"research_file_not_text"}),
            );
        }
    };
    Ok(json!({"path":rel,"kind":"file","bytes":len,"text":text,"truncated":truncated}))
}

pub(super) fn research_files(head: &str, query: router::Query, root: Option<&Path>) -> Response {
    let Some(workspace) = root
        .and_then(research_root)
        .map(|root| root.join("workspace"))
    else {
        return error("503 Service Unavailable", "session_unavailable");
    };
    let rel = query.get("path").unwrap_or("");
    let result = resolve(&workspace, rel).and_then(|(path, meta)| {
        let rel = segments(rel)?.join("/");
        if meta.is_dir() {
            listing(&path, &rel)
        } else if meta.is_file() {
            text_file(&path, &rel, meta.len())
        } else {
            Err("research_path_not_found")
        }
    });
    match result {
        Ok(mut body) => {
            body["v"] = json!(1);
            body["execution_authorized"] = json!(false);
            json_reply(head, body)
        }
        Err(reason @ ("research_path_not_found" | "research_workspace_unavailable")) => {
            error("404 Not Found", reason)
        }
        Err(reason) => error("400 Bad Request", reason),
    }
}
