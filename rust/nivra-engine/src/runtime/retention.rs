//! Opt-in model-archive retention, plus a default size bound for closed sibling
//! sessions. Only model artifacts are packed, deleted or replaced with receipts.
use super::*;
use serde_json::Value;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

#[derive(Default, Serialize)]
pub struct Summary {
    dry_run: bool,
    packed: Vec<String>,
    deleted: Vec<String>,
    would_pack: Vec<String>,
    would_delete: Vec<String>,
    bytes_freed: u64,
    would_compact_model_files: usize,
    compacted_model_files: usize,
}
pub fn entry(config: &Path, apply: bool) -> ExitCode {
    let result = (|| -> Result<()> {
        let c: Config = serde_json::from_slice(
            &crate::read_bounded(config, crate::runtime::config::CONFIG_MAX_BYTES)
                .map_err(|_| "retention_config_invalid")?,
        )?;
        c.validate()?;
        let today = local(millis()).date_naive();
        println!("{}", serde_json::to_string(&run(&c, today, apply)?)?);
        Ok(())
    })();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => {
            eprintln!("retention_failed");
            ExitCode::from(2)
        }
    }
}
fn is_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
}
fn closed_session(path: &Path, date: NaiveDate, c: &Config) -> bool {
    let Some(report) = crate::read_bounded(
        &path.join("report.json"),
        c.dashboard.history_read_max_bytes as u64,
    )
    .ok()
    .and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else {
        return false;
    };
    report["paper_only"] == true
        && report["live_enabled"] == false
        && report["broker"] == "upstox"
        && report["account"] == c.account
        && report["session"] == date.to_string()
        && report["portfolio"]["closed"] == true
        && report["portfolio"]["stopped"] == false
        && report["portfolio"]["halted"] == false
}
fn run_dirs(model: &Path) -> Result<Vec<PathBuf>> {
    if !is_dir(model) {
        return Ok(vec![]);
    }
    let mut runs = Vec::new();
    for entry in fs::read_dir(model)? {
        let path = entry?.path();
        if !is_dir(&path) {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|v| v.to_str())
            .ok_or("retention_name_invalid")?;
        if !super::model_history::valid_id(name)
            || ["prompts", "transcripts", "usage"].contains(&name)
        {
            continue;
        }
        if name.starts_with("harness-") {
            runs.push(path);
        }
    }
    runs.sort();
    Ok(runs)
}
// A minimal ustar writer avoids adding a dependency to the locked Cargo graph.
// The 512-byte blocks and octal field widths are format units, not runtime knobs.
struct Entry {
    source: PathBuf,
    name: String,
    meta: fs::Metadata,
}
fn collect(path: &Path, model: &Path, entries: &mut Vec<Entry>) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() && !meta.is_dir() {
        return Err("retention_special_file_refused".into());
    }
    let name = path
        .strip_prefix(model)?
        .to_str()
        .ok_or("retention_name_invalid")?
        .to_owned();
    if name
        .split('/')
        .any(|part| part.is_empty() || matches!(part, "." | ".."))
    {
        return Err("retention_name_invalid".into());
    }
    let directory = meta.is_dir();
    entries.push(Entry {
        source: path.to_owned(),
        name,
        meta,
    });
    if directory {
        let mut children: Vec<_> = fs::read_dir(path)?
            .map(|e| e.map(|e| e.path()))
            .collect::<std::io::Result<_>>()?;
        children.sort();
        for child in children {
            collect(&child, model, entries)?;
        }
    }
    Ok(())
}
fn octal(field: &mut [u8], number: u64) -> Result<()> {
    let text = format!("{:0width$o}", number, width = field.len() - 1);
    if text.len() >= field.len() {
        return Err("retention_tar_range".into());
    }
    field.fill(0);
    field[..text.len()].copy_from_slice(text.as_bytes());
    Ok(())
}
fn header(entry: &Entry) -> Result<[u8; 512]> {
    let mut block = [0u8; 512];
    let (prefix, name) = if entry.name.len() <= 100 {
        ("", entry.name.as_str())
    } else {
        entry
            .name
            .match_indices('/')
            .rev()
            .find_map(|(at, _)| {
                (at <= 155 && entry.name.len() - at - 1 <= 100)
                    .then_some((&entry.name[..at], &entry.name[at + 1..]))
            })
            .ok_or("retention_tar_name_limit")?
    };
    block[..name.len()].copy_from_slice(name.as_bytes());
    block[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    octal(
        &mut block[100..108],
        u64::from(entry.meta.permissions().mode() & 0o777),
    )?;
    octal(&mut block[108..116], 0)?;
    octal(&mut block[116..124], 0)?;
    octal(
        &mut block[124..136],
        if entry.meta.is_file() {
            entry.meta.len()
        } else {
            0
        },
    )?;
    octal(
        &mut block[136..148],
        entry.meta.modified()?.duration_since(UNIX_EPOCH)?.as_secs(),
    )?;
    block[148..156].fill(b' ');
    block[156] = if entry.meta.is_dir() { b'5' } else { b'0' };
    block[257..263].copy_from_slice(b"ustar\0");
    block[263..265].copy_from_slice(b"00");
    let sum: u64 = block.iter().map(|b| u64::from(*b)).sum();
    let checksum = format!("{sum:06o}\0 ");
    block[148..156].copy_from_slice(checksum.as_bytes());
    Ok(block)
}
fn pack(path: &Path, entries: &[Entry]) -> Result<()> {
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let mut gz = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    for entry in entries {
        gz.write_all(&header(entry)?)?;
        if entry.meta.is_file() {
            let mut input = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&entry.source)?;
            if !input.metadata()?.is_file() {
                return Err("retention_source_changed".into());
            }
            let copied = std::io::copy(&mut input, &mut gz)?;
            if copied != entry.meta.len() {
                return Err("retention_source_changed".into());
            }
            let padding = (512 - copied % 512) % 512;
            gz.write_all(&[0u8; 512][..padding as usize])?;
        }
    }
    gz.write_all(&[0u8; 1024])?;
    gz.finish()?.sync_all()?;
    Ok(())
}
fn retain_transcripts(model: &Path, runs: &[PathBuf]) -> Result<u64> {
    let mut copied = 0u64;
    for run in runs {
        let source = run.join("transcript.ndjson");
        let Ok(meta) = fs::symlink_metadata(&source) else {
            continue;
        };
        if !meta.is_file() {
            return Err("retention_transcript_invalid".into());
        }
        let directory = model.join("transcripts");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&directory)?;
        let name = run
            .file_name()
            .and_then(|v| v.to_str())
            .ok_or("retention_name_invalid")?;
        let target = directory.join(format!("{name}.ndjson"));
        nivra_store::private_path::file_path_ok(&target)?;
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&target)
        {
            Ok(mut output) => {
                let mut input = fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&source)?;
                copied = copied.saturating_add(std::io::copy(&mut input, &mut output)?);
                output.sync_all()?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                // Preserve both artifacts if a previous copy was interrupted.
                let hash = |path: &Path| -> Result<Vec<u8>> {
                    let mut file = fs::OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_NOFOLLOW)
                        .open(path)?;
                    let mut digest = Sha256::new();
                    let mut buffer = [0u8; 8192];
                    loop {
                        let count = file.read(&mut buffer)?;
                        if count == 0 {
                            break;
                        }
                        digest.update(&buffer[..count]);
                    }
                    Ok(digest.finalize().to_vec())
                };
                if hash(&source)? != hash(&target)? {
                    return Err("retention_transcript_conflict".into());
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(copied)
}
pub fn run(c: &Config, today: NaiveDate, apply: bool) -> Result<Summary> {
    let mut summary = Summary {
        dry_run: !apply,
        ..Summary::default()
    };
    let retention = &c.dashboard.retention;
    if retention.pack_after_days.is_none() && retention.delete_after_days.is_none() {
        bound_closed_sessions(c, today, apply, &mut summary)?;
        return Ok(summary);
    }
    c.dashboard.validate()?;
    let root = c.directory.parent().ok_or("retention_root_invalid")?;
    if c.directory.file_name().and_then(|v| v.to_str()) != Some(c.session.to_string().as_str()) {
        return Err("retention_root_invalid".into());
    }
    nivra_store::private_path::file_path_ok(&root.join("retention-scope"))?;
    let mut sessions: Vec<_> = fs::read_dir(root)?
        .map(|e| e.map(|e| e.path()))
        .collect::<std::io::Result<_>>()?;
    sessions.sort();
    for session in sessions {
        if !is_dir(&session) {
            continue;
        }
        let Some(date) = session
            .file_name()
            .and_then(|v| v.to_str())
            .and_then(|v| NaiveDate::parse_from_str(v, "%Y-%m-%d").ok())
        else {
            continue;
        };
        let age = today.signed_duration_since(date).num_days();
        if age <= 0 || !closed_session(&session, date, c) {
            continue;
        }
        let delete = retention
            .delete_after_days
            .is_some_and(|days| age > i64::from(days));
        let should_pack = retention
            .pack_after_days
            .is_some_and(|days| age > i64::from(days));
        if !delete && !should_pack {
            continue;
        }
        let model = session.join("model");
        let runs = run_dirs(&model)?;
        let archive_dir = session.join("model-archive");
        if archive_dir.exists() && !is_dir(&archive_dir) {
            return Err("retention_archive_directory_invalid".into());
        }
        let archive = archive_dir.join(format!("{date}.tar.gz"));
        let temp = archive_dir.join(format!("{date}.tar.gz.tmp"));
        if apply && let Ok(meta) = fs::symlink_metadata(&temp) {
            if !meta.is_file() && !meta.file_type().is_symlink() {
                return Err("retention_temp_invalid".into());
            }
            fs::remove_file(&temp)?;
            if meta.is_file() {
                summary.bytes_freed = summary.bytes_freed.saturating_add(meta.len());
            }
        }
        if delete {
            if runs.is_empty() && !archive.exists() {
                continue;
            }
            summary.would_delete.push(date.to_string());
            if !apply {
                continue;
            }
            let mut entries = Vec::new();
            for run in &runs {
                collect(run, &model, &mut entries)?;
            }
            let copied = retain_transcripts(&model, &runs)?;
            let bytes = entries
                .iter()
                .filter(|e| e.meta.is_file())
                .map(|e| e.meta.len())
                .sum::<u64>();
            if let Ok(meta) = fs::symlink_metadata(&archive) {
                if !meta.is_file() {
                    return Err("retention_archive_invalid".into());
                }
                summary.bytes_freed = summary.bytes_freed.saturating_add(meta.len());
                fs::remove_file(&archive)?;
            }
            for run in &runs {
                fs::remove_dir_all(run)?;
            }
            summary.bytes_freed = summary
                .bytes_freed
                .saturating_add(bytes.saturating_sub(copied));
            summary.deleted.push(date.to_string());
        } else if should_pack && !runs.is_empty() {
            summary.would_pack.push(date.to_string());
            if !apply {
                continue;
            }
            // Never replace a published archive or infer that it covers raw
            // directories left by an interrupted removal or added afterwards.
            if fs::symlink_metadata(&archive).is_ok() {
                return Err("retention_archive_conflict".into());
            }
            let mut entries = Vec::new();
            for run in &runs {
                collect(run, &model, &mut entries)?;
            }
            for entry in &entries {
                let _ = header(entry)?;
            }
            let copied = retain_transcripts(&model, &runs)?;
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&archive_dir)?;
            nivra_store::private_path::file_path_ok(&archive)?;
            pack(&temp, &entries)?;
            fs::rename(&temp, &archive)?;
            fs::File::open(&archive_dir)?.sync_all()?;
            let raw_bytes: u64 = entries
                .iter()
                .filter(|e| e.meta.is_file())
                .map(|e| e.meta.len())
                .sum();
            let archive_bytes = fs::metadata(&archive)?.len();
            for run in &runs {
                fs::remove_dir_all(run)?;
            }
            summary.bytes_freed = summary
                .bytes_freed
                .saturating_add(raw_bytes.saturating_sub(archive_bytes.saturating_add(copied)));
            summary.packed.push(date.to_string());
        }
    }
    bound_closed_sessions(c, today, apply, &mut summary)?;
    Ok(summary)
}

/// Only the large planner artifacts inside a run directory are replaceable.
/// Failure files and transcripts are not model-size ballast.
pub(crate) fn model_artifact_over_cap(name: &str, len: u64, max_bytes: u64) -> bool {
    len > max_bytes && matches!(name, "plan.json" | "output.json" | "input.json")
}

fn model_receipt(name: &str, original: &[u8]) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&serde_json::json!({
        "kind": "compacted_model_artifact",
        "name": name,
        "sha256": super::digest(original),
        "original_bytes": original.len(),
    }))?)
}

fn bound_closed_sessions(
    c: &Config,
    today: NaiveDate,
    apply: bool,
    summary: &mut Summary,
) -> Result<()> {
    if c.directory.file_name().and_then(|v| v.to_str()) != Some(c.session.to_string().as_str()) {
        return Ok(());
    }
    let Some(root) = c.directory.parent() else {
        return Ok(());
    };
    if nivra_store::private_path::file_path_ok(&root.join("retention-scope")).is_err() {
        return Ok(());
    }
    let mut sessions: Vec<_> = fs::read_dir(root)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<_>>()?;
    sessions.sort();
    for session in sessions {
        if !is_dir(&session) {
            continue;
        }
        let Some(date) = session
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| NaiveDate::parse_from_str(name, "%Y-%m-%d").ok())
        else {
            continue;
        };
        // The running paper process keeps `c.directory` open across midnight.
        // Never rewrite that book. Sibling sessions are eligible once closed.
        if date == c.session || today.signed_duration_since(date).num_days() <= 0 {
            continue;
        }
        if !closed_session(&session, date, c) {
            continue;
        }
        compact_model_artifacts(&session, c, apply, summary)?;
    }
    Ok(())
}

fn compact_model_artifacts(
    session: &Path,
    c: &Config,
    apply: bool,
    summary: &mut Summary,
) -> Result<()> {
    let max_bytes = c.dashboard.retention.max_model_file_bytes;
    for run in run_dirs(&session.join("model"))? {
        for name in ["plan.json", "output.json", "input.json"] {
            let path = run.join(name);
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err("retention_special_file_refused".into());
                }
                Ok(meta) if meta.is_file() => meta,
                Ok(_) => return Err("retention_special_file_refused".into()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            if !model_artifact_over_cap(name, meta.len(), max_bytes) {
                continue;
            }
            summary.would_compact_model_files = summary.would_compact_model_files.saturating_add(1);
            if !apply {
                continue;
            }
            let original = fs::read(&path)?;
            let receipt = model_receipt(name, &original)?;
            if receipt.len() as u64 >= meta.len() {
                continue;
            }
            replace_regular_file(&path, &receipt, meta.permissions().mode() & 0o777)?;
            summary.compacted_model_files = summary.compacted_model_files.saturating_add(1);
            summary.bytes_freed = summary
                .bytes_freed
                .saturating_add(meta.len().saturating_sub(receipt.len() as u64));
        }
    }
    Ok(())
}

fn replace_regular_file(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("retention_name_invalid")?;
    let tmp = path.with_file_name(format!(".{name}.retention-tmp"));
    nivra_store::private_path::file_path_ok(&tmp)?;
    if let Ok(meta) = fs::symlink_metadata(&tmp) {
        if !meta.is_file() || meta.file_type().is_symlink() {
            return Err("retention_temp_invalid".into());
        }
        fs::remove_file(&tmp)?;
    }
    {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    if let Some(parent) = path.parent() {
        fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}
