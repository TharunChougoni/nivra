//! Verified zstd-compressed backup of recorded quote observations and receipts.
//!
//! Recorded quotes (`quote_obs`, `feed_obs`, `option_evidence`, and the
//! `receipts` they reference) cannot be re-downloaded once dropped by
//! retention. This module exports completed IST sessions as streamed
//! zstd-compressed NDJSON files accompanied by a `manifest.json` with per-file
//! compressed and uncompressed SHA-256 checksums, byte sizes, and row counts.
//! Verification checks every file on disk and fails closed on missing,
//! symlinked, out-of-tree, hash-mismatched, or corrupt entries.

use super::{ArchiveClient, Result, SCHEMA_VERSION, layout::DAY_MS};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Component, Path, PathBuf},
};

/// Current backup manifest format version.
pub const BACKUP_MANIFEST_VERSION: u32 = 1;

/// Recorded-quote tables exported for every backed-up session.
pub const BACKUP_TABLES: [&str; 4] = ["quote_obs", "feed_obs", "option_evidence", "receipts"];

/// Maximum manifest size accepted during verification (16 MiB).
const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
/// Rows fetched per cursor page during streaming export.
const EXPORT_PAGE_ROWS: usize = 512;
/// Receipt IDs queried per batch when exporting referenced receipt bodies.
const RECEIPT_EXPORT_CHUNK: usize = 1_000;
/// Streaming I/O buffer size.
const IO_BUF_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupManifest {
    pub version: u32,
    pub schema_version: i32,
    pub updated_at_ms: i64,
    pub sessions: Vec<SessionBackup>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionBackup {
    pub session: NaiveDate,
    pub backed_up_at_ms: i64,
    pub files: Vec<BackupFileEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupFileEntry {
    pub table: String,
    pub path: String,
    pub rows: u64,
    pub bytes: u64,
    pub sha256: String,
    pub uncompressed_bytes: u64,
    pub uncompressed_sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BackupReport {
    pub exported_sessions: Vec<NaiveDate>,
    pub skipped_sessions: Vec<NaiveDate>,
    pub total_sessions: usize,
    pub total_rows: u64,
    pub total_bytes: u64,
    pub manifest_sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BackupVerification {
    pub version: u32,
    pub schema_version: i32,
    pub sessions: Vec<NaiveDate>,
    pub files: usize,
    pub total_rows: u64,
    pub total_bytes: u64,
    pub manifest_sha256: String,
}

/// Export recorded quote tables for completed IST sessions into `out_dir`,
/// atomically updating `manifest.json` and verifying the resulting bundle.
///
/// When `requested_sessions` is empty, discovers all completed sessions before
/// `now_ms`'s IST date that hold recorded quote data and skips sessions already
/// verified in `out_dir/manifest.json`. When explicit dates are given, every
/// date must be strictly before today's IST date.
pub fn backup_quotes(
    db: &mut ArchiveClient,
    out_dir: &Path,
    requested_sessions: &[NaiveDate],
    now_ms: i64,
) -> Result<BackupReport> {
    super::require_current_version(db)?;
    let today = nivra_core::time::ist_date_opt(now_ms).ok_or("archive_backup_clock_invalid")?;

    let existing = prepare_output_dir(out_dir)?;
    let mut by_session: BTreeMap<NaiveDate, SessionBackup> = existing
        .map(|manifest| {
            manifest
                .sessions
                .into_iter()
                .map(|entry| (entry.session, entry))
                .collect()
        })
        .unwrap_or_default();

    let (to_export, skipped_sessions) = if requested_sessions.is_empty() {
        let candidates = completed_quote_sessions(db, today)?;
        let mut export = Vec::new();
        let mut skipped = Vec::new();
        for day in candidates {
            if by_session.contains_key(&day) {
                skipped.push(day);
            } else {
                export.push(day);
            }
        }
        (export, skipped)
    } else {
        let mut unique: Vec<NaiveDate> = requested_sessions.to_vec();
        unique.sort_unstable();
        unique.dedup();
        if unique.iter().any(|day| *day >= today) {
            return Err("archive_backup_session_not_completed".into());
        }
        (unique, Vec::new())
    };

    let mut exported_sessions = Vec::with_capacity(to_export.len());
    for session in to_export {
        let backup = export_session(db, out_dir, session, now_ms)?;
        by_session.insert(session, backup);
        exported_sessions.push(session);
    }

    let manifest = BackupManifest {
        version: BACKUP_MANIFEST_VERSION,
        schema_version: SCHEMA_VERSION,
        updated_at_ms: now_ms,
        sessions: by_session.into_values().collect(),
    };
    write_manifest_atomic(out_dir, &manifest)?;
    let verified = verify_backup(out_dir)?;

    Ok(BackupReport {
        exported_sessions,
        skipped_sessions,
        total_sessions: verified.sessions.len(),
        total_rows: verified.total_rows,
        total_bytes: verified.total_bytes,
        manifest_sha256: verified.manifest_sha256,
    })
}

/// Verify `dir/manifest.json` and every compressed session archive it names.
/// Fails closed with a snake_case error on missing, symlinked, out-of-tree,
/// hash-mismatched, or corrupt files.
pub fn verify_backup(dir: &Path) -> Result<BackupVerification> {
    ensure_real_directory(dir)?;
    let (manifest, manifest_sha256) = read_and_validate_manifest(dir)?;
    let mut sessions = Vec::with_capacity(manifest.sessions.len());
    let mut files = 0usize;
    let mut total_rows = 0u64;
    let mut total_bytes = 0u64;

    for session in &manifest.sessions {
        for entry in &session.files {
            verify_file_entry(dir, entry)?;
            files += 1;
            total_rows = total_rows.saturating_add(entry.rows);
            total_bytes = total_bytes.saturating_add(entry.bytes);
        }
        sessions.push(session.session);
    }

    Ok(BackupVerification {
        version: manifest.version,
        schema_version: manifest.schema_version,
        sessions,
        files,
        total_rows,
        total_bytes,
        manifest_sha256,
    })
}

/// Verify `dir` and require that every session date in `required_sessions` is
/// completely covered by the verified backup manifest.
pub fn require_sessions_backed_up(
    dir: &Path,
    required_sessions: &[NaiveDate],
) -> Result<BackupVerification> {
    let verified = verify_backup(dir)?;
    let covered: BTreeSet<NaiveDate> = verified.sessions.iter().copied().collect();
    if required_sessions.iter().any(|day| !covered.contains(day)) {
        return Err("archive_backup_session_uncovered".into());
    }
    Ok(verified)
}

fn prepare_output_dir(out_dir: &Path) -> Result<Option<BackupManifest>> {
    match fs::symlink_metadata(out_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err("archive_backup_dir_invalid".into());
            }
            let manifest_path = out_dir.join("manifest.json");
            match fs::symlink_metadata(&manifest_path) {
                Ok(_) => {
                    // Fail closed if the existing backup is damaged before updating it.
                    verify_backup(out_dir)?;
                    let (manifest, _) = read_and_validate_manifest(out_dir)?;
                    Ok(Some(manifest))
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let mut entries =
                        fs::read_dir(out_dir).map_err(|_| "archive_backup_dir_invalid")?;
                    if entries.next().is_some() {
                        return Err("archive_backup_dir_not_empty".into());
                    }
                    Ok(None)
                }
                Err(_) => Err("archive_backup_manifest_unreadable".into()),
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(out_dir)
                .map_err(|_| "archive_backup_dir_create_failed")?;
            Ok(None)
        }
        Err(_) => Err("archive_backup_dir_invalid".into()),
    }
}

fn ensure_real_directory(dir: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(dir).map_err(|_| "archive_backup_dir_missing")?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err("archive_backup_dir_invalid".into());
    }
    Ok(())
}

fn read_and_validate_manifest(dir: &Path) -> Result<(BackupManifest, String)> {
    let path = dir.join("manifest.json");
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err("archive_backup_manifest_missing".into());
        }
        Err(_) => return Err("archive_backup_manifest_unreadable".into()),
    };
    let meta = file
        .metadata()
        .map_err(|_| "archive_backup_manifest_unreadable")?;
    if !meta.is_file() || meta.len() > MAX_MANIFEST_BYTES {
        return Err("archive_backup_manifest_invalid".into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "archive_backup_manifest_unreadable")?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err("archive_backup_manifest_invalid".into());
    }
    let manifest: BackupManifest =
        serde_json::from_slice(&bytes).map_err(|_| "archive_backup_manifest_invalid")?;
    validate_manifest_structure(&manifest)?;
    let sha256 = nivra_core::hash::sha256_hex(&bytes);
    Ok((manifest, sha256))
}

fn validate_manifest_structure(manifest: &BackupManifest) -> Result<()> {
    if manifest.version != BACKUP_MANIFEST_VERSION
        || manifest.schema_version <= 0
        || manifest.updated_at_ms < 0
    {
        return Err("archive_backup_manifest_invalid".into());
    }
    let mut seen_sessions = BTreeSet::new();
    let mut seen_paths = BTreeSet::new();
    for session in &manifest.sessions {
        if session.backed_up_at_ms < 0 || !seen_sessions.insert(session.session) {
            return Err("archive_backup_manifest_invalid".into());
        }
        let mut tables = BTreeSet::new();
        for entry in &session.files {
            if !BACKUP_TABLES.contains(&entry.table.as_str())
                || !tables.insert(entry.table.as_str())
                || !safe_relative_path(&entry.path)
                || !seen_paths.insert(entry.path.as_str())
                || !nivra_core::hash::is_sha256_hex(&entry.sha256)
                || !nivra_core::hash::is_sha256_hex(&entry.uncompressed_sha256)
            {
                return Err("archive_backup_manifest_invalid".into());
            }
        }
        if tables.len() != BACKUP_TABLES.len() {
            return Err("archive_backup_manifest_invalid".into());
        }
    }
    Ok(())
}

fn safe_relative_path(raw: &str) -> bool {
    if raw.is_empty() || raw.contains(['\\', '\0']) {
        return false;
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        return false;
    }
    let mut saw_normal = false;
    for component in path.components() {
        match component {
            Component::Normal(_) => saw_normal = true,
            _ => return false,
        }
    }
    saw_normal
}

fn verify_no_symlink_components(root: &Path, relative: &str) -> Result<PathBuf> {
    let mut current = root.to_path_buf();
    for component in Path::new(relative).components() {
        let Component::Normal(segment) = component else {
            return Err("archive_backup_manifest_invalid".into());
        };
        current.push(segment);
        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err("archive_backup_manifest_invalid".into());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err("archive_backup_file_missing".into());
            }
            Err(_) => return Err("archive_backup_file_unreadable".into()),
        }
    }
    Ok(current)
}

fn verify_file_entry(dir: &Path, entry: &BackupFileEntry) -> Result<()> {
    let path = verify_no_symlink_components(dir, &entry.path)?;
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err("archive_backup_file_missing".into());
        }
        Err(_) => return Err("archive_backup_file_unreadable".into()),
    };
    let meta = file
        .metadata()
        .map_err(|_| "archive_backup_file_unreadable")?;
    if !meta.is_file() {
        return Err("archive_backup_file_unreadable".into());
    }
    if meta.len() != entry.bytes {
        return Err("archive_backup_hash_mismatch".into());
    }

    // First verify the compressed bytes on disk against the manifest digest so
    // any bit flip or truncation reports a deterministic hash mismatch.
    let mut compressed_hasher = Sha256::new();
    let mut compressed_bytes = 0u64;
    let mut buf = vec![0u8; IO_BUF_BYTES];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|_| "archive_backup_file_unreadable")?;
        if n == 0 {
            break;
        }
        compressed_hasher.update(&buf[..n]);
        compressed_bytes = compressed_bytes.saturating_add(n as u64);
    }
    let compressed_sha256 = nivra_core::hash::hex_encode(&compressed_hasher.finalize());
    if compressed_bytes != entry.bytes || compressed_sha256 != entry.sha256 {
        return Err("archive_backup_hash_mismatch".into());
    }

    // Re-open and stream-decompress to prove the zstd payload is readable and
    // matches the recorded uncompressed hash, size, and NDJSON row count.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .map_err(|_| "archive_backup_file_unreadable")?;
    let mut decoder =
        zstd::stream::read::Decoder::new(file).map_err(|_| "archive_backup_corrupt")?;
    let mut raw_hasher = Sha256::new();
    let mut raw_bytes = 0u64;
    let mut lines = 0u64;
    let mut last_byte = None;
    loop {
        let n = decoder
            .read(&mut buf)
            .map_err(|_| "archive_backup_corrupt")?;
        if n == 0 {
            break;
        }
        let slice = &buf[..n];
        raw_hasher.update(slice);
        raw_bytes = raw_bytes.saturating_add(n as u64);
        lines = lines.saturating_add(slice.iter().filter(|&&b| b == b'\n').count() as u64);
        last_byte = slice.last().copied();
    }
    if raw_bytes > 0 && last_byte != Some(b'\n') {
        return Err("archive_backup_corrupt".into());
    }
    let raw_sha256 = nivra_core::hash::hex_encode(&raw_hasher.finalize());
    if raw_bytes != entry.uncompressed_bytes
        || raw_sha256 != entry.uncompressed_sha256
        || lines != entry.rows
    {
        return Err("archive_backup_corrupt".into());
    }
    Ok(())
}

/// Stream NDJSON lines into a zstd-compressed file, computing compressed and
/// uncompressed SHA-256 digests and atomically renaming into place on finish.
pub(crate) struct ZstdTableWriter {
    encoder: zstd::stream::write::Encoder<'static, HashingWriter<File>>,
    tmp_path: PathBuf,
    final_path: PathBuf,
    rel_path: String,
    table: &'static str,
    rows: u64,
    uncompressed_bytes: u64,
    uncompressed_hasher: Sha256,
}

struct HashingWriter<W> {
    inner: W,
    hasher: Sha256,
    bytes: u64,
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.hasher.update(&buf[..written]);
        self.bytes = self.bytes.saturating_add(written as u64);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl ZstdTableWriter {
    pub(crate) fn create(dir: &Path, session: NaiveDate, table: &'static str) -> Result<Self> {
        let rel_path = format!("sessions/{session}/{table}.ndjson.zst");
        let final_path = dir.join(&rel_path);
        if let Some(parent) = final_path.parent() {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .map_err(|_| "archive_backup_write_failed")?;
        }
        let tmp_path = dir.join(format!(
            "sessions/{session}/.{table}.ndjson.zst.tmp.{}",
            std::process::id()
        ));
        let _ = fs::remove_file(&tmp_path);
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp_path)
            .map_err(|_| "archive_backup_write_failed")?;
        let hashing = HashingWriter {
            inner: file,
            hasher: Sha256::new(),
            bytes: 0,
        };
        let encoder = zstd::stream::write::Encoder::new(hashing, 3)
            .map_err(|_| "archive_backup_write_failed")?;
        Ok(Self {
            encoder,
            tmp_path,
            final_path,
            rel_path,
            table,
            rows: 0,
            uncompressed_bytes: 0,
            uncompressed_hasher: Sha256::new(),
        })
    }

    pub(crate) fn write_json_line(&mut self, value: &Value) -> Result<()> {
        let mut line = serde_json::to_vec(value).map_err(|_| "archive_backup_write_failed")?;
        line.push(b'\n');
        self.uncompressed_hasher.update(&line);
        self.uncompressed_bytes = self.uncompressed_bytes.saturating_add(line.len() as u64);
        self.rows = self.rows.saturating_add(1);
        self.encoder
            .write_all(&line)
            .map_err(|_| "archive_backup_write_failed")?;
        Ok(())
    }

    pub(crate) fn finish(self) -> Result<BackupFileEntry> {
        let writer = self
            .encoder
            .finish()
            .map_err(|_| "archive_backup_write_failed")?;
        writer
            .inner
            .sync_all()
            .map_err(|_| "archive_backup_write_failed")?;
        let bytes = writer.bytes;
        let sha256 = nivra_core::hash::hex_encode(&writer.hasher.finalize());
        let uncompressed_sha256 =
            nivra_core::hash::hex_encode(&self.uncompressed_hasher.finalize());
        drop(writer.inner);
        fs::rename(&self.tmp_path, &self.final_path).map_err(|_| "archive_backup_write_failed")?;
        if let Some(parent) = self.final_path.parent()
            && let Ok(dir) = File::open(parent)
        {
            let _ = dir.sync_all();
        }
        Ok(BackupFileEntry {
            table: self.table.to_owned(),
            path: self.rel_path,
            rows: self.rows,
            bytes,
            sha256,
            uncompressed_bytes: self.uncompressed_bytes,
            uncompressed_sha256,
        })
    }
}

pub(crate) fn write_manifest_atomic(dir: &Path, manifest: &BackupManifest) -> Result<()> {
    let encoded = serde_json::to_vec_pretty(manifest).map_err(|_| "archive_backup_write_failed")?;
    let tmp = dir.join(format!(".manifest.json.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .map_err(|_| "archive_backup_write_failed")?;
    file.write_all(&encoded)
        .map_err(|_| "archive_backup_write_failed")?;
    file.write_all(b"\n")
        .map_err(|_| "archive_backup_write_failed")?;
    file.sync_all().map_err(|_| "archive_backup_write_failed")?;
    drop(file);
    fs::rename(&tmp, dir.join("manifest.json")).map_err(|_| "archive_backup_write_failed")?;
    if let Ok(handle) = File::open(dir) {
        let _ = handle.sync_all();
    }
    Ok(())
}

/// Discover completed IST dates strictly before `today` that have recorded
/// rows in `quote_obs`, `feed_obs`, or `option_evidence`.
fn completed_quote_sessions(db: &mut ArchiveClient, today: NaiveDate) -> Result<Vec<NaiveDate>> {
    let mut candidates = BTreeSet::new();
    let chunk_rows = db.query(
        "SELECT range_start_integer, range_end_integer
           FROM timescaledb_information.chunks
          WHERE hypertable_schema = current_schema()
            AND hypertable_name IN ('quote_obs', 'feed_obs', 'option_evidence')
          ORDER BY range_start_integer",
        &[],
    )?;
    for row in chunk_rows {
        let start_ms: i64 = row.get(0);
        let end_ms: i64 = row.get(1);
        if end_ms <= start_ms {
            continue;
        }
        let Some(first) = nivra_core::time::ist_date_opt(start_ms) else {
            continue;
        };
        let Some(last) = nivra_core::time::ist_date_opt(end_ms.saturating_sub(1)) else {
            continue;
        };
        let mut day = first;
        while day <= last && day < today {
            candidates.insert(day);
            let Some(next) = day.succ_opt() else {
                break;
            };
            day = next;
        }
    }

    let mut present = Vec::new();
    for day in candidates {
        let start_ms = nivra_core::time::ist_midnight_ms(day);
        let end_ms = start_ms + DAY_MS;
        let has_rows: bool = db
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM quote_obs WHERE receipt_ms >= $1 AND receipt_ms < $2 LIMIT 1)
                     OR EXISTS(SELECT 1 FROM feed_obs WHERE receipt_ms >= $1 AND receipt_ms < $2 LIMIT 1)
                     OR EXISTS(SELECT 1 FROM option_evidence WHERE session = $3 LIMIT 1)",
                &[&start_ms, &end_ms, &day],
            )?
            .get(0);
        if has_rows {
            present.push(day);
        }
    }
    Ok(present)
}

fn export_session(
    db: &mut ArchiveClient,
    out_dir: &Path,
    session: NaiveDate,
    now_ms: i64,
) -> Result<SessionBackup> {
    let start_ms = nivra_core::time::ist_midnight_ms(session);
    let end_ms = start_ms + DAY_MS;

    let mut tx = db
        .build_transaction()
        .isolation_level(postgres::IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()?;
    tx.batch_execute(
        "SET LOCAL work_mem = '8MB';
         SET LOCAL max_parallel_workers_per_gather = 0;
         SET LOCAL statement_timeout = 0",
    )?;

    let mut receipt_ids = BTreeSet::new();
    let quote_entry = export_quote_obs(
        &mut tx,
        out_dir,
        session,
        start_ms,
        end_ms,
        &mut receipt_ids,
    )?;
    let feed_entry = export_feed_obs(
        &mut tx,
        out_dir,
        session,
        start_ms,
        end_ms,
        &mut receipt_ids,
    )?;
    let option_entry = export_option_evidence(&mut tx, out_dir, session)?;
    let receipt_entry = export_receipts(&mut tx, out_dir, session, &receipt_ids)?;
    tx.commit()?;

    Ok(SessionBackup {
        session,
        backed_up_at_ms: now_ms,
        files: vec![quote_entry, feed_entry, option_entry, receipt_entry],
    })
}

fn export_quote_obs(
    tx: &mut postgres::Transaction<'_>,
    out_dir: &Path,
    session: NaiveDate,
    start_ms: i64,
    end_ms: i64,
    receipt_ids: &mut BTreeSet<i64>,
) -> Result<BackupFileEntry> {
    let mut writer = ZstdTableWriter::create(out_dir, session, "quote_obs")?;
    tx.query(
        "DECLARE nivra_backup_quote_obs NO SCROLL CURSOR FOR
         SELECT i.key, q.receipt_ms, q.source_ms, q.purpose, q.ltp,
                q.bid, q.ask, q.bid_qty, q.ask_qty, q.volume,
                q.lower_circuit, q.upper_circuit, q.receipt_id,
                q.session_vwap, q.total_buy_qty, q.total_sell_qty
           FROM quote_obs q
           JOIN instruments i ON i.id = q.instrument_id
          WHERE q.receipt_ms >= $1 AND q.receipt_ms < $2
          ORDER BY q.receipt_ms, q.receipt_id, i.key",
        &[&start_ms, &end_ms],
    )?;
    loop {
        let rows = tx.query(
            &format!("FETCH {EXPORT_PAGE_ROWS} FROM nivra_backup_quote_obs"),
            &[],
        )?;
        if rows.is_empty() {
            break;
        }
        for row in &rows {
            let receipt_id: i64 = row.get(12);
            receipt_ids.insert(receipt_id);
            writer.write_json_line(&json!({
                "instrument_key": row.get::<_, String>(0),
                "receipt_ms": row.get::<_, i64>(1),
                "source_ms": row.get::<_, i64>(2),
                "purpose": row.get::<_, i16>(3),
                "ltp": row.get::<_, i64>(4),
                "bid": row.get::<_, Option<i64>>(5),
                "ask": row.get::<_, Option<i64>>(6),
                "bid_qty": row.get::<_, Option<i64>>(7),
                "ask_qty": row.get::<_, Option<i64>>(8),
                "volume": row.get::<_, i64>(9),
                "lower_circuit": row.get::<_, i64>(10),
                "upper_circuit": row.get::<_, i64>(11),
                "receipt_id": receipt_id,
                "session_vwap": row.get::<_, Option<i64>>(13),
                "total_buy_qty": row.get::<_, Option<i64>>(14),
                "total_sell_qty": row.get::<_, Option<i64>>(15),
            }))?;
        }
        if rows.len() < EXPORT_PAGE_ROWS {
            break;
        }
    }
    tx.batch_execute("CLOSE nivra_backup_quote_obs")?;
    writer.finish()
}

fn export_feed_obs(
    tx: &mut postgres::Transaction<'_>,
    out_dir: &Path,
    session: NaiveDate,
    start_ms: i64,
    end_ms: i64,
    receipt_ids: &mut BTreeSet<i64>,
) -> Result<BackupFileEntry> {
    let mut writer = ZstdTableWriter::create(out_dir, session, "feed_obs")?;
    tx.query(
        "DECLARE nivra_backup_feed_obs NO SCROLL CURSOR FOR
         SELECT i.key, f.receipt_ms, f.source_ms, f.purpose, f.ltp,
                f.bid, f.ask, f.bid_qty, f.ask_qty, f.volume,
                f.open_interest, f.session_vwap, f.total_buy_qty,
                f.total_sell_qty, f.deeper_bids, f.receipt_id
           FROM feed_obs f
           JOIN instruments i ON i.id = f.instrument_id
          WHERE f.receipt_ms >= $1 AND f.receipt_ms < $2
          ORDER BY f.receipt_ms, f.receipt_id, i.key",
        &[&start_ms, &end_ms],
    )?;
    loop {
        let rows = tx.query(
            &format!("FETCH {EXPORT_PAGE_ROWS} FROM nivra_backup_feed_obs"),
            &[],
        )?;
        if rows.is_empty() {
            break;
        }
        for row in &rows {
            let receipt_id: i64 = row.get(15);
            receipt_ids.insert(receipt_id);
            let deeper_bids: postgres::types::Json<Value> = row.get(14);
            writer.write_json_line(&json!({
                "instrument_key": row.get::<_, String>(0),
                "receipt_ms": row.get::<_, i64>(1),
                "source_ms": row.get::<_, i64>(2),
                "purpose": row.get::<_, i16>(3),
                "ltp": row.get::<_, i64>(4),
                "bid": row.get::<_, Option<i64>>(5),
                "ask": row.get::<_, Option<i64>>(6),
                "bid_qty": row.get::<_, Option<i64>>(7),
                "ask_qty": row.get::<_, Option<i64>>(8),
                "volume": row.get::<_, i64>(9),
                "open_interest": row.get::<_, Option<i64>>(10),
                "session_vwap": row.get::<_, Option<i64>>(11),
                "total_buy_qty": row.get::<_, Option<i64>>(12),
                "total_sell_qty": row.get::<_, Option<i64>>(13),
                "deeper_bids": deeper_bids.0,
                "receipt_id": receipt_id,
            }))?;
        }
        if rows.len() < EXPORT_PAGE_ROWS {
            break;
        }
    }
    tx.batch_execute("CLOSE nivra_backup_feed_obs")?;
    writer.finish()
}

fn export_option_evidence(
    tx: &mut postgres::Transaction<'_>,
    out_dir: &Path,
    session: NaiveDate,
) -> Result<BackupFileEntry> {
    let mut writer = ZstdTableWriter::create(out_dir, session, "option_evidence")?;
    tx.query(
        "DECLARE nivra_backup_option_evidence NO SCROLL CURSOR FOR
         SELECT id, session, at_ms, kind, quotes, missing_quotes, has_spot, body
           FROM option_evidence
          WHERE session = $1
          ORDER BY at_ms, kind, id",
        &[&session],
    )?;
    loop {
        let rows = tx.query(
            &format!("FETCH {EXPORT_PAGE_ROWS} FROM nivra_backup_option_evidence"),
            &[],
        )?;
        if rows.is_empty() {
            break;
        }
        for row in &rows {
            let body: postgres::types::Json<Value> = row.get(7);
            writer.write_json_line(&json!({
                "id": row.get::<_, i64>(0),
                "session": row.get::<_, NaiveDate>(1).to_string(),
                "at_ms": row.get::<_, i64>(2),
                "kind": row.get::<_, String>(3),
                "quotes": row.get::<_, i32>(4),
                "missing_quotes": row.get::<_, i32>(5),
                "has_spot": row.get::<_, bool>(6),
                "body": body.0,
            }))?;
        }
        if rows.len() < EXPORT_PAGE_ROWS {
            break;
        }
    }
    tx.batch_execute("CLOSE nivra_backup_option_evidence")?;
    writer.finish()
}

fn export_receipts(
    tx: &mut postgres::Transaction<'_>,
    out_dir: &Path,
    session: NaiveDate,
    receipt_ids: &BTreeSet<i64>,
) -> Result<BackupFileEntry> {
    let mut writer = ZstdTableWriter::create(out_dir, session, "receipts")?;
    let all_ids: Vec<i64> = receipt_ids.iter().copied().collect();
    let mut exported = 0usize;
    for chunk in all_ids.chunks(RECEIPT_EXPORT_CHUNK) {
        let rows = tx.query(
            "SELECT id, kind, requested_ms, received_ms,
                    encode(sha256, 'hex'),
                    replace(encode(body, 'base64'), E'\n', '')
               FROM receipts
              WHERE id = ANY($1)
              ORDER BY id",
            &[&chunk],
        )?;
        if rows.len() != chunk.len() {
            return Err("archive_backup_receipt_missing".into());
        }
        for row in &rows {
            exported += 1;
            writer.write_json_line(&json!({
                "id": row.get::<_, i64>(0),
                "kind": row.get::<_, i16>(1),
                "requested_ms": row.get::<_, i64>(2),
                "received_ms": row.get::<_, i64>(3),
                "sha256": row.get::<_, String>(4),
                "body_zstd_base64": row.get::<_, String>(5),
            }))?;
        }
    }
    if exported != all_ids.len() {
        return Err("archive_backup_receipt_missing".into());
    }
    writer.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_sample_bundle(dir: &Path, sessions: &[NaiveDate]) -> BackupManifest {
        let mut session_entries = Vec::new();
        for &session in sessions {
            let mut files = Vec::new();
            for table in BACKUP_TABLES {
                let mut writer = ZstdTableWriter::create(dir, session, table).unwrap();
                writer
                    .write_json_line(&json!({"session": session.to_string(), "table": table}))
                    .unwrap();
                files.push(writer.finish().unwrap());
            }
            session_entries.push(SessionBackup {
                session,
                backed_up_at_ms: 1_795_000_000_000,
                files,
            });
        }
        let manifest = BackupManifest {
            version: BACKUP_MANIFEST_VERSION,
            schema_version: SCHEMA_VERSION,
            updated_at_ms: 1_795_000_000_000,
            sessions: session_entries,
        };
        write_manifest_atomic(dir, &manifest).unwrap();
        manifest
    }

    #[test]
    fn backup_verification_checks_hashes_corruption_missing_files_and_session_coverage() {
        let dir = tempfile::tempdir().unwrap();
        let d1 = NaiveDate::from_ymd_opt(2026, 11, 16).unwrap();
        let d2 = NaiveDate::from_ymd_opt(2026, 11, 17).unwrap();
        let d3 = NaiveDate::from_ymd_opt(2026, 11, 18).unwrap();

        let manifest = write_sample_bundle(dir.path(), &[d1, d2]);
        let verified = verify_backup(dir.path()).unwrap();
        assert_eq!(verified.sessions, vec![d1, d2]);
        assert_eq!(verified.files, 8);
        assert_eq!(verified.total_rows, 8);
        assert!(verified.total_bytes > 0);
        assert!(nivra_core::hash::is_sha256_hex(&verified.manifest_sha256));

        // Covered sessions pass; an uncovered session refuses fail-closed.
        require_sessions_backed_up(dir.path(), &[d1, d2]).unwrap();
        assert_eq!(
            require_sessions_backed_up(dir.path(), &[d1, d3])
                .unwrap_err()
                .to_string(),
            "archive_backup_session_uncovered"
        );

        // Flipping one byte of a compressed file fails with hash mismatch.
        let target = dir.path().join(&manifest.sessions[0].files[0].path);
        let original = fs::read(&target).unwrap();
        let mut tampered = original.clone();
        tampered[0] ^= 0xff;
        fs::write(&target, &tampered).unwrap();
        assert_eq!(
            verify_backup(dir.path()).unwrap_err().to_string(),
            "archive_backup_hash_mismatch"
        );
        assert_eq!(
            require_sessions_backed_up(dir.path(), &[d1])
                .unwrap_err()
                .to_string(),
            "archive_backup_hash_mismatch"
        );

        // Removing a file fails closed with missing file.
        fs::remove_file(&target).unwrap();
        assert_eq!(
            verify_backup(dir.path()).unwrap_err().to_string(),
            "archive_backup_file_missing"
        );
        fs::write(&target, &original).unwrap();
        verify_backup(dir.path()).unwrap();

        // A path traversal entry in manifest.json is refused.
        let mut bad_manifest = manifest.clone();
        bad_manifest.sessions[0].files[0].path = "../escape.ndjson.zst".into();
        write_manifest_atomic(dir.path(), &bad_manifest).unwrap();
        assert_eq!(
            verify_backup(dir.path()).unwrap_err().to_string(),
            "archive_backup_manifest_invalid"
        );

        // A missing manifest refuses cleanly.
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(
            require_sessions_backed_up(empty.path(), &[d1])
                .unwrap_err()
                .to_string(),
            "archive_backup_manifest_missing"
        );
    }
}
