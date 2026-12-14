//! Compact, SHA-256-verified on-disk bar tape for `archive_bars`.
//!
//! Eliminates both the preliminary duplicate archive scan in `runner::swing`
//! and repeated PostgreSQL reads across backtests over the same pinned daily
//! release or unchanged public archive watermark.
//!
//! Layout:
//!   MAGIC (8B: "NVABC001")
//!   keys: u32 count + [var_u64 len, utf8 bytes]*
//!   batches: [u8 tag=1, delta_at: var_i64, bar_count: var_u64, bars...]*
//!   end_marker: u8 tag=0
//!   metadata (at `meta_offset`):
//!     snapshot_json: u32 len + bytes
//!     coverage_json: u32 len + bytes
//!   meta_offset: u64 (little-endian)
//!   sha256: [u8; 32] (SHA-256 of everything before these 32 bytes)

use chrono::Datelike;
use nivra_core::{corporate::PriceBasis, hash::hex_encode};
use nivra_store::market_archive::{
    self, ArchiveBarWatermark, ArchiveClient, Bar, BarCoverage, BarSnapshot, BarSnapshotBuilder,
    BarUnit, BarWindow, ReleaseRef,
};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

const MAGIC: &[u8; 8] = b"NVABC001";
const IO_BUF_BYTES: usize = 256 * 1024;
const MAX_CACHE_FILES: usize = 8;
const MAX_KEYS: usize = 50_000;
const MAX_KEY_BYTES: usize = 256;
const MAX_BARS_PER_BATCH: usize = 50_000;
const MAX_META_BYTES: usize = 16 * 1024 * 1024;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Resolve the persistent cache directory, or `None` when explicitly disabled.
pub(super) fn cache_dir() -> Option<PathBuf> {
    match std::env::var_os("NIVRA_ARCHIVE_BARS_CACHE_DIR") {
        Some(val) if val.is_empty() || val == "off" || val == "0" => None,
        Some(val) => Some(PathBuf::from(val)),
        None => Some(std::env::temp_dir().join("nivra-archive-bars-cache")),
    }
}

fn spool_dir() -> PathBuf {
    cache_dir().unwrap_or_else(|| std::env::temp_dir().join("nivra-archive-bars-spool"))
}

fn hash_window(hash: &mut Sha256, window: &BarWindow) {
    hash.update([match window.unit {
        BarUnit::Day => 1u8,
        BarUnit::Minute => 2u8,
    }]);
    hash.update(window.from.num_days_from_ce().to_le_bytes());
    hash.update(window.to.num_days_from_ce().to_le_bytes());
    hash.update([match window.price_basis {
        PriceBasis::RecordedActionAdjusted => 1u8,
        PriceBasis::Source => 2u8,
    }]);
    match &window.instruments {
        None => hash.update([0u8]),
        Some(keys) => {
            hash.update([1u8]);
            hash.update((keys.len() as u64).to_le_bytes());
            for key in keys {
                hash.update((key.len() as u64).to_le_bytes());
                hash.update(key.as_bytes());
            }
        }
    }
}

fn release_cache_key(name: &str, manifest_sha256: &str, window: &BarWindow) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(MAGIC);
    hash.update([1u8]);
    hash.update((name.len() as u64).to_le_bytes());
    hash.update(name.as_bytes());
    hash.update((manifest_sha256.len() as u64).to_le_bytes());
    hash.update(manifest_sha256.as_bytes());
    hash_window(&mut hash, window);
    hash.finalize().into()
}

fn public_cache_key(watermark: &ArchiveBarWatermark, window: &BarWindow) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(MAGIC);
    hash.update([2u8]);
    hash.update((watermark.database.len() as u64).to_le_bytes());
    hash.update(watermark.database.as_bytes());
    hash.update(watermark.max_receipt_id.to_le_bytes());
    hash.update(watermark.max_instrument_id.to_le_bytes());
    hash.update(watermark.instrument_count.to_le_bytes());
    hash.update(watermark.corporate_action_count.to_le_bytes());
    hash.update(watermark.max_corporate_action_ms.to_le_bytes());
    hash.update(watermark.minute_chunk_count.to_le_bytes());
    hash.update(watermark.minute_chunk_min_ms.to_le_bytes());
    hash.update(watermark.minute_chunk_max_ms.to_le_bytes());
    hash_window(&mut hash, window);
    hash.finalize().into()
}

fn cache_path(dir: &Path, key: &[u8; 32]) -> PathBuf {
    dir.join(format!("{}.bin", hex_encode(key)))
}

struct HashWriter<W> {
    inner: W,
    hasher: Sha256,
    written: u64,
}

impl<W: Write> HashWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            written: 0,
        }
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        self.hasher.update(buf);
        self.inner.write_all(buf)?;
        self.written += buf.len() as u64;
        Ok(())
    }

    fn write_u8(&mut self, v: u8) -> io::Result<()> {
        self.write_all(&[v])
    }

    fn write_u32(&mut self, v: u32) -> io::Result<()> {
        self.write_all(&v.to_le_bytes())
    }

    fn write_u64(&mut self, v: u64) -> io::Result<()> {
        self.write_all(&v.to_le_bytes())
    }

    fn write_var_u64(&mut self, mut v: u64) -> io::Result<()> {
        let mut buf = [0u8; 10];
        let mut i = 0;
        loop {
            let mut byte = (v & 0x7F) as u8;
            v >>= 7;
            if v != 0 {
                byte |= 0x80;
            }
            buf[i] = byte;
            i += 1;
            if v == 0 {
                break;
            }
        }
        self.write_all(&buf[..i])
    }

    fn write_var_i64(&mut self, v: i64) -> io::Result<()> {
        self.write_var_u64(zigzag_encode(v))
    }

    fn write_str(&mut self, s: &str) -> io::Result<()> {
        self.write_var_u64(s.len() as u64)?;
        self.write_all(s.as_bytes())
    }

    fn finish_with_digest(mut self) -> io::Result<()> {
        let digest: [u8; 32] = self.hasher.finalize().into();
        self.inner.write_all(&digest)?;
        self.inner.flush()
    }
}

struct HashReader<R> {
    inner: R,
    hasher: Sha256,
}

impl<R: Read> HashReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> io::Result<()> {
        self.inner.read_exact(buf)?;
        self.hasher.update(buf);
        Ok(())
    }

    fn read_u8(&mut self) -> io::Result<u8> {
        let mut b = [0u8; 1];
        self.read_exact(&mut b)?;
        Ok(b[0])
    }

    fn read_u32(&mut self) -> io::Result<u32> {
        let mut b = [0u8; 4];
        self.read_exact(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    fn read_u64(&mut self) -> io::Result<u64> {
        let mut b = [0u8; 8];
        self.read_exact(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    fn read_var_u64(&mut self) -> io::Result<u64> {
        let mut out = 0u64;
        let mut shift = 0u32;
        loop {
            let b = self.read_u8()?;
            if shift == 63 && b > 1 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "varint_overflow",
                ));
            }
            out |= u64::from(b & 0x7F) << shift;
            if (b & 0x80) == 0 {
                return Ok(out);
            }
            shift += 7;
            if shift > 63 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "varint_overflow",
                ));
            }
        }
    }

    fn read_var_i64(&mut self) -> io::Result<i64> {
        Ok(zigzag_decode(self.read_var_u64()?))
    }

    fn read_str(&mut self) -> io::Result<String> {
        let len = usize::try_from(self.read_var_u64()?)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "string_len_overflow"))?;
        if len > MAX_KEY_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "string_len_limit",
            ));
        }
        let mut buf = vec![0u8; len];
        self.read_exact(&mut buf)?;
        String::from_utf8(buf)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid_utf8"))
    }

    fn read_blob(&mut self, max: usize) -> io::Result<Vec<u8>> {
        let len = self.read_u32()? as usize;
        if len > max {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "meta_blob_limit",
            ));
        }
        let mut buf = vec![0u8; len];
        self.read_exact(&mut buf)?;
        Ok(buf)
    }

    fn verify_footer(mut self) -> io::Result<()> {
        let expected: [u8; 32] = self.hasher.finalize().into();
        let mut actual = [0u8; 32];
        self.inner.read_exact(&mut actual)?;
        let mut extra = [0u8; 1];
        if self.inner.read(&mut extra)? != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "cache_trailing_bytes",
            ));
        }
        if actual != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "cache_digest_mismatch",
            ));
        }
        Ok(())
    }
}

fn zigzag_encode(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

fn zigzag_decode(u: u64) -> i64 {
    ((u >> 1) as i64) ^ -((u & 1) as i64)
}

/// An immutable prepared bar tape ready to replay without re-reading PostgreSQL.
pub struct PreparedBarTape {
    pub snapshot: BarSnapshot,
    pub coverage: BarCoverage,
    path: PathBuf,
    temporary: bool,
}

impl Drop for PreparedBarTape {
    fn drop(&mut self) {
        if self.temporary {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl PreparedBarTape {
    /// Remove a persistent cache file if replay detects corruption.
    pub(super) fn invalidate_if_persistent(&self) {
        if !self.temporary {
            let _ = fs::remove_file(&self.path);
        }
    }

    /// Stream every `(at_ms, keys, bars)` batch from the tape and verify the
    /// trailing SHA-256 over the entire file before returning `Ok(coverage)`.
    pub(super) fn replay_batches(
        &self,
        mut on_batch: impl FnMut(i64, &[String], &[Bar]) -> super::Result<()>,
    ) -> std::result::Result<BarCoverage, TapeReadError> {
        let file = File::open(&self.path).map_err(|_| TapeReadError::Corrupt)?;
        let mut r = HashReader::new(BufReader::with_capacity(IO_BUF_BYTES, file));
        let mut magic = [0u8; 8];
        r.read_exact(&mut magic)
            .map_err(|_| TapeReadError::Corrupt)?;
        if &magic != MAGIC {
            return Err(TapeReadError::Corrupt);
        }
        let keys_count = r.read_u32().map_err(|_| TapeReadError::Corrupt)? as usize;
        if keys_count > MAX_KEYS {
            return Err(TapeReadError::Corrupt);
        }
        let mut keys = Vec::with_capacity(keys_count);
        for _ in 0..keys_count {
            keys.push(r.read_str().map_err(|_| TapeReadError::Corrupt)?);
        }
        let mut bars = Vec::new();
        let mut prev_at = 0i64;
        let mut first = true;
        loop {
            let tag = r.read_u8().map_err(|_| TapeReadError::Corrupt)?;
            match tag {
                0 => break,
                1 => {
                    let delta = r.read_var_i64().map_err(|_| TapeReadError::Corrupt)?;
                    let at = if first {
                        first = false;
                        delta
                    } else {
                        prev_at.checked_add(delta).ok_or(TapeReadError::Corrupt)?
                    };
                    prev_at = at;
                    let count =
                        usize::try_from(r.read_var_u64().map_err(|_| TapeReadError::Corrupt)?)
                            .map_err(|_| TapeReadError::Corrupt)?;
                    if count > MAX_BARS_PER_BATCH {
                        return Err(TapeReadError::Corrupt);
                    }
                    bars.clear();
                    for _ in 0..count {
                        let instrument =
                            usize::try_from(r.read_var_u64().map_err(|_| TapeReadError::Corrupt)?)
                                .map_err(|_| TapeReadError::Corrupt)?;
                        if instrument >= keys.len() {
                            return Err(TapeReadError::Corrupt);
                        }
                        let open = r.read_var_i64().map_err(|_| TapeReadError::Corrupt)?;
                        let high = open
                            .checked_add(r.read_var_i64().map_err(|_| TapeReadError::Corrupt)?)
                            .ok_or(TapeReadError::Corrupt)?;
                        let low = open
                            .checked_add(r.read_var_i64().map_err(|_| TapeReadError::Corrupt)?)
                            .ok_or(TapeReadError::Corrupt)?;
                        let close = open
                            .checked_add(r.read_var_i64().map_err(|_| TapeReadError::Corrupt)?)
                            .ok_or(TapeReadError::Corrupt)?;
                        let volume = r.read_var_i64().map_err(|_| TapeReadError::Corrupt)?;
                        bars.push(Bar {
                            instrument,
                            open,
                            high,
                            low,
                            close,
                            volume,
                        });
                    }
                    on_batch(at, &keys, &bars).map_err(TapeReadError::Callback)?;
                }
                _ => return Err(TapeReadError::Corrupt),
            }
        }
        let snap_bytes = r
            .read_blob(MAX_META_BYTES)
            .map_err(|_| TapeReadError::Corrupt)?;
        let cov_bytes = r
            .read_blob(MAX_META_BYTES)
            .map_err(|_| TapeReadError::Corrupt)?;
        let _meta_offset = r.read_u64().map_err(|_| TapeReadError::Corrupt)?;
        r.verify_footer().map_err(|_| TapeReadError::Corrupt)?;
        let snap: BarSnapshot =
            serde_json::from_slice(&snap_bytes).map_err(|_| TapeReadError::Corrupt)?;
        let cov: BarCoverage =
            serde_json::from_slice(&cov_bytes).map_err(|_| TapeReadError::Corrupt)?;
        if snap != self.snapshot {
            return Err(TapeReadError::Corrupt);
        }
        Ok(cov)
    }
}

pub(super) enum TapeReadError {
    Corrupt,
    Callback(Box<dyn std::error::Error>),
}

/// Read only the trailing metadata from an existing cache file so `prepare_tape`
/// can supply `snapshot` and `coverage` immediately; full SHA-256 verification
/// runs during `replay_batches`.
fn read_cached_metadata(path: &Path) -> io::Result<(BarSnapshot, BarCoverage)> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    if len < 8 + 8 + 32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cache_too_short",
        ));
    }
    let mut magic = [0u8; 8];
    file.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cache_magic_mismatch",
        ));
    }
    file.seek(SeekFrom::Start(len - 40))?;
    let mut offset_buf = [0u8; 8];
    file.read_exact(&mut offset_buf)?;
    let meta_offset = u64::from_le_bytes(offset_buf);
    if meta_offset < 8 || meta_offset >= len - 40 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cache_meta_offset_invalid",
        ));
    }
    file.seek(SeekFrom::Start(meta_offset))?;
    let read_blob = |f: &mut File| -> io::Result<Vec<u8>> {
        let mut lb = [0u8; 4];
        f.read_exact(&mut lb)?;
        let sz = u32::from_le_bytes(lb) as usize;
        if sz > MAX_META_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "meta_blob_limit",
            ));
        }
        let mut buf = vec![0u8; sz];
        f.read_exact(&mut buf)?;
        Ok(buf)
    };
    let snap_bytes = read_blob(&mut file)?;
    let cov_bytes = read_blob(&mut file)?;
    let snapshot = serde_json::from_slice(&snap_bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "snapshot_json_invalid"))?;
    let coverage = serde_json::from_slice(&cov_bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "coverage_json_invalid"))?;
    Ok((snapshot, coverage))
}

/// Prepare an immutable bar tape from either a pinned `research_history`
/// release or the public archive, reading PostgreSQL at most once on a cache
/// miss and zero times for bar rows on a cache hit.
///
/// Pinned releases always verify completeness and unit (`day`) against
/// PostgreSQL before accepting a cache hit, preserving `NoIncompleteReleaseRead`
/// and `SingleSourcePerPartition`.
pub fn prepare_tape(
    db: &mut ArchiveClient,
    release: Option<&ReleaseRef>,
    window: &BarWindow,
    budget: Duration,
) -> super::Result<(Option<ReleaseRef>, PreparedBarTape)> {
    let persistent_dir = cache_dir();
    let (resolved_release, cache_key, wm_before) = match release {
        Some(rel) => {
            let info = market_archive::resolve_daily_release(db, rel)?;
            let key = release_cache_key(&info.name, &info.manifest_sha256, window);
            (
                Some(ReleaseRef::pinned(info.name, info.manifest_sha256)),
                Some(key),
                None,
            )
        }
        None => {
            let wm = persistent_dir
                .as_ref()
                .and_then(|_| market_archive::bar_watermark(db).ok());
            let key = wm.as_ref().map(|w| public_cache_key(w, window));
            (None, key, wm)
        }
    };

    if let (Some(dir), Some(key)) = (&persistent_dir, &cache_key) {
        let path = cache_path(dir, key);
        if path.exists() {
            match read_cached_metadata(&path) {
                Ok((snapshot, coverage)) => {
                    return Ok((
                        resolved_release,
                        PreparedBarTape {
                            snapshot,
                            coverage,
                            path,
                            temporary: false,
                        },
                    ));
                }
                Err(_) => {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }

    let dir = spool_dir();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dir.join(format!(".tmp-{}-{seq}.bin", std::process::id()));
    let file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp_path)?;
    let mut writer = HashWriter::new(BufWriter::with_capacity(IO_BUF_BYTES, file));
    writer.write_all(MAGIC)?;

    let deadline = Instant::now() + budget;
    let mut snapshot = BarSnapshotBuilder::default();
    let mut wrote_keys = false;
    let mut prev_at = 0i64;
    let mut first_batch = true;

    let read_res = market_archive::read_source_batches(
        db,
        resolved_release.as_ref(),
        window,
        budget,
        |at, keys, bars| {
            if Instant::now() >= deadline {
                return Err("archive_bars_wall_budget".into());
            }
            if !wrote_keys {
                writer.write_u32(u32::try_from(keys.len())?)?;
                for key in keys {
                    writer.write_str(key)?;
                }
                wrote_keys = true;
            }
            snapshot.push(at, keys, bars);
            writer.write_u8(1)?;
            let delta = if first_batch {
                first_batch = false;
                at
            } else {
                at - prev_at
            };
            prev_at = at;
            writer.write_var_i64(delta)?;
            writer.write_var_u64(bars.len() as u64)?;
            for bar in bars {
                writer.write_var_u64(bar.instrument as u64)?;
                writer.write_var_i64(bar.open)?;
                writer.write_var_i64(bar.high - bar.open)?;
                writer.write_var_i64(bar.low - bar.open)?;
                writer.write_var_i64(bar.close - bar.open)?;
                writer.write_var_i64(bar.volume)?;
            }
            Ok(())
        },
    );
    let coverage = match read_res {
        Ok(cov) => cov,
        Err(err) => {
            drop(writer);
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
    };
    if !wrote_keys {
        writer.write_u32(0)?;
    }
    writer.write_u8(0)?;
    let snapshot = snapshot.finish();
    let meta_offset = writer.written;
    let snap_bytes = serde_json::to_vec(&snapshot)?;
    let cov_bytes = serde_json::to_vec(&coverage)?;
    writer.write_u32(u32::try_from(snap_bytes.len())?)?;
    writer.write_all(&snap_bytes)?;
    writer.write_u32(u32::try_from(cov_bytes.len())?)?;
    writer.write_all(&cov_bytes)?;
    writer.write_u64(meta_offset)?;
    if let Err(err) = writer.finish_with_digest() {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }

    let can_persist = match (&persistent_dir, &cache_key, &wm_before) {
        (Some(_), Some(_), None) => true,
        (Some(_), Some(_), Some(before)) => market_archive::bar_watermark(db)
            .ok()
            .is_some_and(|after| &after == before),
        _ => false,
    };
    if can_persist && let (Some(pdir), Some(key)) = (&persistent_dir, &cache_key) {
        let final_path = cache_path(pdir, key);
        if fs::rename(&tmp_path, &final_path).is_ok() {
            prune_old_files(pdir, &final_path);
            return Ok((
                resolved_release,
                PreparedBarTape {
                    snapshot,
                    coverage,
                    path: final_path,
                    temporary: false,
                },
            ));
        }
    }

    Ok((
        resolved_release,
        PreparedBarTape {
            snapshot,
            coverage,
            path: tmp_path,
            temporary: true,
        },
    ))
}

fn prune_old_files(dir: &Path, keep: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p == keep {
                return None;
            }
            let name = e.file_name();
            let name = name.to_str()?;
            if !name.ends_with(".bin") || name.starts_with(".tmp-") {
                return None;
            }
            let mtime = e.metadata().ok()?.modified().ok()?;
            Some((mtime, p))
        })
        .collect();
    if files.len() < MAX_CACHE_FILES {
        return;
    }
    files.sort_by_key(|(mtime, _)| *mtime);
    let drop_count = files.len() + 1 - MAX_CACHE_FILES;
    for (_, path) in files.into_iter().take(drop_count) {
        let _ = fs::remove_file(path);
    }
}
