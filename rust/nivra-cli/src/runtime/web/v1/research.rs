//! `GET /api/v1/research` and `/api/v1/research/files`: what the research
//! lane did and wrote, read only. The record comes from `research.sqlite`
//! opened read only; the workspace view lists directories and returns text
//! files under `<sessions>/research/workspace`, never following a link.
use super::journal;
use super::ops::{AGENT_FILES, AGENT_JOURNAL_MAX_BYTES, agent_turn_row, trigger_row};
use super::*;
use serde_json::{Value, json};
use std::os::unix::fs::OpenOptionsExt;

/// Research turns and trigger journal rows one read returns, newest first.
const MAX_TURNS: usize = 50;
const MAX_TRIGGERS: usize = 100;
/// Ideas one read returns, each with up to four experiments and findings.
const MAX_IDEAS: usize = 30;
const MAX_ENTRIES: usize = 500;
const MAX_FILE_BYTES: u64 = 512 * 1024;
const TEXT_EXTENSIONS: [&str; 9] = [
    "md", "txt", "json", "py", "csv", "yaml", "yml", "toml", "ndjson",
];

/// The research root beside the session directories.
fn research_root(session_root: &Path) -> Option<PathBuf> {
    Some(session_root.parent()?.join("research"))
}

pub(super) fn research(head: &str, root: Option<&Path>) -> Response {
    let Some(session_root) = root else {
        return error("503 Service Unavailable", "session_unavailable");
    };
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
    let research = research_root(session_root);
    let memory = research
        .as_deref()
        .ok_or("research_store_unavailable")
        .and_then(|root| {
            let store = nivra_store::research_memory::Store::open_read_only(root)
                .map_err(|error| error.0)?;
            store
                .history(&nivra_store::research_memory::HistoryQuery {
                    campaign_id: None,
                    family: None,
                    mechanism: None,
                    parent_experiment_id: None,
                    before_id: None,
                    limit: MAX_IDEAS,
                })
                .map_err(|error| error.0)
        })
        .map_or_else(
            |reason| json!({"unavailable":true,"reason":reason}),
            |history| json!(history),
        );
    let workspace = research
        .map(|root| root.join("workspace"))
        .is_some_and(|path| std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()));
    json_reply(
        head,
        json!({"v":1,"turns":turns,"triggers":triggers,"memory":memory,
            "workspace":{"available":workspace},"execution_authorized":false}),
    )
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
    if truncated {
        // Cut back to a character boundary.
        while !bytes.is_empty() && std::str::from_utf8(&bytes).is_err() {
            bytes.pop();
        }
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return Ok(
            json!({"path":rel,"kind":"file","bytes":len,"text":null,"reason":"research_file_not_text"}),
        );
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
