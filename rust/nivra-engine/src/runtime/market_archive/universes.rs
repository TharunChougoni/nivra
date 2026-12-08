use super::{ArchiveClient, Config, Result};
use chrono::NaiveDate;
use nivra_core::execution::Instrument;
use nivra_store::market_archive::{MAX_SESSION_UNIVERSE_INSTRUMENTS, write_session_universe};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

pub(super) fn parse_manifest(path: &Path) -> Result<(NaiveDate, Vec<Instrument>)> {
    let bytes =
        crate::read_bounded(path, 8_000_000).map_err(|_| "archive_session_universe_unreadable")?;
    let value: Value =
        serde_json::from_slice(&bytes).map_err(|_| "archive_session_universe_invalid")?;
    let session: NaiveDate = serde_json::from_value(value["session"].clone())
        .map_err(|_| "archive_session_universe_invalid")?;
    let instruments: Vec<Instrument> = serde_json::from_value(value["instruments"].clone())
        .map_err(|_| "archive_session_universe_invalid")?;
    if instruments.is_empty() || instruments.len() > MAX_SESSION_UNIVERSE_INSTRUMENTS {
        return Err("archive_session_universe_invalid".into());
    }
    Ok((session, instruments))
}

pub(super) fn import_manifest(db: &mut ArchiveClient, path: &Path) -> Result<(NaiveDate, bool)> {
    let (session, instruments) = parse_manifest(path)?;
    let inserted = write_session_universe(db, session, &instruments)?;
    Ok((session, inserted))
}

fn collect_directory(dir: &Path, out: &mut Vec<PathBuf>, allow_empty: bool) -> Result<()> {
    let direct = dir.join("wide-universe.json");
    match fs::symlink_metadata(&direct) {
        Ok(_) => {
            out.push(direct);
            return Ok(());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err("archive_session_universe_unreadable".into()),
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if allow_empty && error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(());
        }
        Err(_) => return Err("archive_session_universe_unreadable".into()),
    };
    let mut children = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|_| "archive_session_universe_unreadable")?;
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            let candidate = entry.path().join("wide-universe.json");
            match fs::symlink_metadata(&candidate) {
                Ok(_) => children.push(candidate),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err("archive_session_universe_unreadable".into()),
            }
        }
    }
    children.sort();
    if children.is_empty() && !allow_empty {
        return Err("archive_session_universe_missing".into());
    }
    out.extend(children);
    Ok(())
}

pub(super) fn import_from_paths(
    db: &mut ArchiveClient,
    config: &Config,
    paths: &[PathBuf],
) -> Result<Value> {
    let mut candidates = Vec::new();
    if paths.is_empty() {
        let root = crate::runtime::rollover::root(config)?;
        collect_directory(&root, &mut candidates, true)?;
        let current = config.directory.join("wide-universe.json");
        match fs::symlink_metadata(&current) {
            Ok(_) => candidates.push(current),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("archive_session_universe_unreadable".into()),
        }
    } else {
        for path in paths {
            let meta = match fs::symlink_metadata(path) {
                Ok(meta) => meta,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Err("archive_session_universe_missing".into());
                }
                Err(_) => return Err("archive_session_universe_unreadable".into()),
            };
            if meta.is_file() {
                candidates.push(path.clone());
            } else if meta.is_dir() {
                collect_directory(path, &mut candidates, false)?;
            } else {
                return Err("archive_session_universe_invalid".into());
            }
        }
    }
    let mut unique = BTreeMap::new();
    for candidate in candidates {
        let key = fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
        unique.entry(key).or_insert(candidate);
    }
    let mut inserted = 0usize;
    let mut verified = 0usize;
    let mut sessions = BTreeSet::new();
    for manifest in unique.into_values() {
        let (session, is_new) = import_manifest(db, &manifest)?;
        sessions.insert(session);
        if is_new {
            inserted += 1;
        } else {
            verified += 1;
        }
    }
    Ok(json!({
        "inserted": inserted,
        "verified": verified,
        "sessions": sessions,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_parser_and_directory_collector_validate_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let valid_day = dir.path().join("2026-11-25");
        fs::create_dir(&valid_day).unwrap();
        let manifest = valid_day.join("wide-universe.json");
        fs::write(
            &manifest,
            json!({
                "session": "2026-11-25",
                "instruments": [
                    {"key": "NSE_EQ|INE000000001", "symbol": "AAA", "series": "EQ", "tick": "0.05"}
                ]
            })
            .to_string(),
        )
        .unwrap();
        let (session, instruments) = parse_manifest(&manifest).unwrap();
        assert_eq!(session, "2026-11-25".parse::<NaiveDate>().unwrap());
        assert_eq!(instruments.len(), 1);

        let mut found = Vec::new();
        collect_directory(dir.path(), &mut found, false).unwrap();
        assert_eq!(found, std::slice::from_ref(&manifest));

        let empty = dir.path().join("empty");
        fs::create_dir(&empty).unwrap();
        assert_eq!(
            collect_directory(&empty, &mut Vec::new(), false)
                .unwrap_err()
                .to_string(),
            "archive_session_universe_missing"
        );
        collect_directory(&empty, &mut Vec::new(), true).unwrap();

        let bad = dir.path().join("bad.json");
        fs::write(
            &bad,
            json!({"session": "2026-11-25", "instruments": []}).to_string(),
        )
        .unwrap();
        assert_eq!(
            parse_manifest(&bad).unwrap_err().to_string(),
            "archive_session_universe_invalid"
        );
    }
}
