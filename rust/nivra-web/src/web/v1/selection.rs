//! The dashboard's read-only selection history for the current session.
use super::journal;
use super::ops::{AGENT_FILES, AGENT_JOURNAL_MAX_BYTES};
use super::*;
use nivra_core::book::SleeveId;
use serde_json::{Value, json};

const MAX_HISTORY: usize = 100;
const MAX_RECORD_BYTES: u64 = 1_048_576;

fn selection_row(line: Value) -> Value {
    match line["event"].as_str() {
        Some("selection") => json!({"record":line["record"]}),
        Some("desk_decision")
            if matches!(line.get("choice"), Some(Value::String(_) | Value::Null)) =>
        {
            json!({"desk":{
                "at_ms":line["at_ms"].as_i64(), "sleeve":line["sleeve"].as_str(), "state":line["state"].as_str(),
                "choice":line["choice"], "refusal":line["refusal"].as_str(),
            }})
        }
        _ => Value::Null,
    }
}

fn read_selection_record(
    sessions: &Path,
    sleeve: SleeveId,
) -> std::result::Result<Option<Value>, &'static str> {
    let path = sessions
        .join("strategy-rotation")
        .join("selection")
        .join(format!("{}.json", sleeve.as_str()));
    match std::fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("selection_unreadable"),
    }
    let bytes = crate::read_bounded(&path, MAX_RECORD_BYTES).map_err(|_| "selection_unreadable")?;
    let record: Value = serde_json::from_slice(&bytes).map_err(|_| "selection_unreadable")?;
    if record["sleeve"].as_str() != Some(sleeve.as_str()) {
        return Err("selection_unreadable");
    }
    Ok(Some(record))
}

fn latest(root: &Path) -> std::result::Result<Vec<Value>, &'static str> {
    let Some(sessions) = root.parent() else {
        return Ok(Vec::new());
    };
    let session: Option<chrono::NaiveDate> = root
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.parse().ok());
    let mut records = Vec::new();
    for sleeve in SleeveId::ALL {
        if let Some(record) = read_selection_record(sessions, sleeve)? {
            let record_session = record["session"]
                .as_str()
                .and_then(|s| s.parse::<chrono::NaiveDate>().ok());
            if session.is_none_or(|date| record_session == Some(date)) {
                records.push(record);
            }
        }
    }
    Ok(records)
}

pub(super) fn selection(head: &str, query: router::Query, root: Option<&Path>) -> Response {
    let Some(root) = root else {
        return error("503 Service Unavailable", "session_unavailable");
    };
    let limit = match page_limit(&query, "limit", 50, MAX_HISTORY) {
        Ok(limit) => limit,
        Err(reason) => return error("400 Bad Request", reason),
    };
    let offset = match page_offset(&query, "cursor") {
        Ok(offset) => offset,
        Err(reason) => return error("400 Bad Request", reason),
    };
    let dir = root.join("model").join("agent");
    let read = journal::with_journals(
        [(dir.join(AGENT_FILES[1]), selection_row as journal::Project)],
        AGENT_JOURNAL_MAX_BYTES,
        |[triggers]| {
            let rows = || {
                triggers
                    .rows()
                    .rev()
                    .filter_map(|row| row.get("record"))
                    .filter(|row| row.is_object())
            };
            let desk = SleeveId::ALL
                .into_iter()
                .filter_map(|sleeve| {
                    triggers.rows().rev().find_map(|row| {
                        let decision = &row["desk"];
                        (decision["sleeve"] == sleeve.as_str()).then(|| decision.clone())
                    })
                })
                .collect::<Vec<_>>();
            let total = rows().count();
            let page = rows().skip(offset).take(limit).cloned().collect::<Vec<_>>();
            (page, total, triggers.not_loaded, desk)
        },
    );
    let Ok((page, total, not_loaded, desk)) = read else {
        return error("503 Service Unavailable", "agent_journal_unavailable");
    };
    let latest = match latest(root) {
        Ok(latest) => latest,
        Err(reason) => return error("503 Service Unavailable", reason),
    };
    let next = (offset + page.len() < total).then(|| (offset + page.len()).to_string());
    json_reply(
        head,
        json!({
            "v":1,"desk":desk,"latest":latest,"history":page,"total":total,"next":next,
            "truncated":not_loaded > 0,"rows_not_loaded":not_loaded,
            "execution_authorized":false
        }),
    )
}
