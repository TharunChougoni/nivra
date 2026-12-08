//! Bounded updater preflight status projection read by the runtime dashboard
//! and CLI updater.

use crate::read_bounded;
use std::path::Path;

fn valid_stable_tag(s: &str) -> bool {
    let fields: Vec<_> = s.strip_prefix('v').unwrap_or(s).split('.').collect();
    if fields.len() != 3 {
        return false;
    }
    fields.iter().all(|part| {
        !(part.is_empty() || part.len() > 1 && part.starts_with('0'))
            && part.bytes().all(|b| b.is_ascii_digit())
            && part.parse::<u32>().is_ok()
    })
}

/// Read the bounded preflight failure projection from `<state>/preflight-failure.json`.
pub fn preflight_status(state: &Path) -> Option<serde_json::Value> {
    let bytes = read_bounded(&state.join("preflight-failure.json"), 4096).ok()?;
    let record: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let reason = record["reason"].as_str()?;
    if reason.len() > 64
        || !reason
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return None;
    }
    let phase = record["phase"]
        .as_str()
        .filter(|p| *p == "candidate" || *p == "rollback")?;
    let version = record["version"]
        .as_str()
        .filter(|v| v.len() <= 32 && valid_stable_tag(v));
    Some(serde_json::json!({
        "reason": reason,
        "phase": phase,
        "version": version,
        "since": record["at"].as_str().filter(|a| a.len() <= 40),
    }))
}

/// Bounded dashboard projection: a reason code and timestamps, never config bytes.
pub fn dashboard_status() -> serde_json::Value {
    let Ok(home) = std::env::var("HOME") else {
        return serde_json::Value::Null;
    };
    let state = Path::new(&home).join(".local/state/nivra");
    let Some(preflight) = preflight_status(&state) else {
        return serde_json::Value::Null;
    };
    serde_json::json!({
        "status": "preflight_failed",
        "reason": preflight["reason"],
        "version": preflight["version"],
        "phase": preflight["phase"],
        "since": preflight["since"],
    })
}
