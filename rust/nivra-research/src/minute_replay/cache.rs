//! Compact, immutable on-disk day-tape cache for `minute_replay`.
//!
//! Keyed by `(format version, authoritative public archive watermark, warmup &
//! scored date range, universe size, instrument split, ordered master keys)`
//! and protected by a trailing SHA-256 over the entire header and body. Writes
//! go to a unique temp file with private permissions and rename atomically only
//! after every day completes cleanly and the archive watermark is unchanged.
//! Reads stream one `PreparedDay` at a time with bounded memory and verify the
//! trailing SHA-256 before returning; any corrupt or truncated file is removed
//! so the caller discards the speculative replay and falls back to PostgreSQL.

use super::{PreparedDay, Request};
use chrono::{Datelike, NaiveDate};
use nivra_core::{hash::hex_encode, research::Tier};
use nivra_store::market_archive::{ArchiveBarWatermark, Bar};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, BufReader, BufWriter, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

const MAGIC: &[u8; 8] = b"NVMRC002";
const IO_BUF_BYTES: usize = 256 * 1024;
const MAX_CACHE_FILES: usize = 8;
const MAX_DAYS: usize = 4_096;
const MAX_KEYS_PER_DAY: usize = 10_000;
const MAX_KEY_BYTES: usize = 256;
const MAX_BATCHES_PER_DAY: usize = 2_048;
const MAX_BARS_PER_BATCH: usize = 10_000;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Resolve the cache directory, or `None` if explicitly disabled via env.
pub(super) fn cache_dir() -> Option<PathBuf> {
    match std::env::var_os("NIVRA_MINUTE_REPLAY_CACHE_DIR") {
        Some(val) if val.is_empty() || val == "off" || val == "0" => None,
        Some(val) => Some(PathBuf::from(val)),
        None => Some(std::env::temp_dir().join("nivra-minute-replay-cache")),
    }
}

/// Cryptographic key for one exact public archive watermark, date range,
/// liquidity ranking parameters, split and master instrument set.
pub(super) fn cache_key(
    watermark: &ArchiveBarWatermark,
    warmup_from: NaiveDate,
    request: &Request,
) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(MAGIC);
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
    hash.update(warmup_from.num_days_from_ce().to_le_bytes());
    hash.update(request.from.num_days_from_ce().to_le_bytes());
    hash.update(request.to.num_days_from_ce().to_le_bytes());
    hash.update((request.universe_size as u64).to_le_bytes());
    match &request.instrument_split {
        None => hash.update([0u8]),
        Some((split, tier)) => {
            hash.update([1u8]);
            hash.update([split.explore_mod]);
            hash.update((split.salt.len() as u64).to_le_bytes());
            hash.update(split.salt.as_bytes());
            hash.update([match tier {
                Tier::Explore => 1u8,
                Tier::Validate => 2u8,
            }]);
        }
    }
    hash.update((request.instruments.len() as u64).to_le_bytes());
    for key in request.instruments.keys() {
        hash.update((key.len() as u64).to_le_bytes());
        hash.update(key.as_bytes());
    }
    hash.finalize().into()
}

pub(super) fn cache_path(dir: &Path, key: &[u8; 32]) -> PathBuf {
    dir.join(format!("{}.bin", hex_encode(key)))
}

struct HashWriter<W> {
    inner: W,
    hasher: Sha256,
}

impl<W: Write> HashWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        self.hasher.update(buf);
        self.inner.write_all(buf)
    }

    fn write_u32(&mut self, v: u32) -> io::Result<()> {
        self.write_all(&v.to_le_bytes())
    }

    fn write_i32(&mut self, v: i32) -> io::Result<()> {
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

    fn read_i32(&mut self) -> io::Result<i32> {
        let mut b = [0u8; 4];
        self.read_exact(&mut b)?;
        Ok(i32::from_le_bytes(b))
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

pub(super) struct CacheWriter {
    dir: PathBuf,
    tmp_path: PathBuf,
    final_path: PathBuf,
    expected_days: usize,
    written_days: usize,
    writer: Option<HashWriter<BufWriter<File>>>,
    committed: bool,
}

impl CacheWriter {
    pub(super) fn create(dir: &Path, key: &[u8; 32], expected_days: usize) -> io::Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let final_path = cache_path(dir, key);
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = dir.join(format!(
            ".tmp-{}-{}-{}.bin",
            hex_encode(&key[..8]),
            std::process::id(),
            seq
        ));
        let file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp_path)?;
        let mut writer = HashWriter::new(BufWriter::with_capacity(IO_BUF_BYTES, file));
        writer.write_all(MAGIC)?;
        writer.write_u32(
            u32::try_from(expected_days)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too_many_days"))?,
        )?;
        Ok(Self {
            dir: dir.to_path_buf(),
            tmp_path,
            final_path,
            expected_days,
            written_days: 0,
            writer: Some(writer),
            committed: false,
        })
    }

    pub(super) fn write_day(&mut self, day: &PreparedDay) -> io::Result<()> {
        let w = self
            .writer
            .as_mut()
            .ok_or_else(|| io::Error::other("cache_writer_closed"))?;
        w.write_i32(day.day.num_days_from_ce())?;
        w.write_u32(
            u32::try_from(day.selected.len())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too_many_selected"))?,
        )?;
        for key in &day.selected {
            w.write_str(key)?;
        }
        w.write_u32(
            u32::try_from(day.day_keys.len())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too_many_keys"))?,
        )?;
        for key in &day.day_keys {
            w.write_str(key)?;
        }
        w.write_u32(
            u32::try_from(day.batches.len())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too_many_batches"))?,
        )?;
        let mut prev_at = 0i64;
        for (i, (at, bars)) in day.batches.iter().enumerate() {
            let delta = if i == 0 { *at } else { at - prev_at };
            prev_at = *at;
            w.write_var_i64(delta)?;
            w.write_var_u64(bars.len() as u64)?;
            for bar in bars {
                w.write_var_u64(bar.instrument as u64)?;
                w.write_var_i64(bar.open)?;
                w.write_var_i64(bar.high - bar.open)?;
                w.write_var_i64(bar.low - bar.open)?;
                w.write_var_i64(bar.close - bar.open)?;
                w.write_var_i64(bar.volume)?;
            }
        }
        self.written_days += 1;
        Ok(())
    }

    pub(super) fn finish(mut self) -> io::Result<()> {
        if self.written_days != self.expected_days {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "cache_day_count_mismatch",
            ));
        }
        let writer = self
            .writer
            .take()
            .ok_or_else(|| io::Error::other("cache_writer_closed"))?;
        writer.finish_with_digest()?;
        fs::rename(&self.tmp_path, &self.final_path)?;
        self.committed = true;
        prune_old_files(&self.dir, &self.final_path);
        Ok(())
    }
}

impl Drop for CacheWriter {
    fn drop(&mut self) {
        self.writer.take();
        if !self.committed {
            let _ = fs::remove_file(&self.tmp_path);
        }
    }
}

pub(super) struct CacheReader {
    reader: HashReader<BufReader<File>>,
    remaining: usize,
}

impl CacheReader {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let mut reader = HashReader::new(BufReader::with_capacity(IO_BUF_BYTES, file));
        let mut magic = [0u8; 8];
        reader.read_exact(&mut magic)?;
        if &magic != MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "cache_magic_mismatch",
            ));
        }
        let day_count = reader.read_u32()? as usize;
        if day_count > MAX_DAYS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "cache_day_count_limit",
            ));
        }
        Ok(Self {
            reader,
            remaining: day_count,
        })
    }

    pub(super) fn remaining(&self) -> usize {
        self.remaining
    }

    pub(super) fn next_day(&mut self) -> io::Result<Option<PreparedDay>> {
        if self.remaining == 0 {
            return Ok(None);
        }
        self.remaining -= 1;
        let r = &mut self.reader;
        let day = NaiveDate::from_num_days_from_ce_opt(r.read_i32()?)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid_date"))?;
        let selected_count = r.read_u32()? as usize;
        if selected_count > MAX_KEYS_PER_DAY {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "selected_count_limit",
            ));
        }
        let mut selected = Vec::with_capacity(selected_count);
        for _ in 0..selected_count {
            selected.push(r.read_str()?);
        }
        let keys_count = r.read_u32()? as usize;
        if keys_count > MAX_KEYS_PER_DAY {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "keys_count_limit",
            ));
        }
        let mut day_keys = Vec::with_capacity(keys_count);
        for _ in 0..keys_count {
            day_keys.push(r.read_str()?);
        }
        let batch_count = r.read_u32()? as usize;
        if batch_count > MAX_BATCHES_PER_DAY {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "batch_count_limit",
            ));
        }
        let mut batches = Vec::with_capacity(batch_count);
        let mut prev_at = 0i64;
        for i in 0..batch_count {
            let delta = r.read_var_i64()?;
            let at = if i == 0 {
                delta
            } else {
                prev_at.checked_add(delta).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "timestamp_overflow")
                })?
            };
            prev_at = at;
            let bar_count = usize::try_from(r.read_var_u64()?)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bar_count_overflow"))?;
            if bar_count > MAX_BARS_PER_BATCH {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "bar_count_limit",
                ));
            }
            let mut bars = Vec::with_capacity(bar_count);
            for _ in 0..bar_count {
                let instrument = usize::try_from(r.read_var_u64()?).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "instrument_overflow")
                })?;
                if instrument >= day_keys.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "instrument_index_oob",
                    ));
                }
                let open = r.read_var_i64()?;
                let high = open
                    .checked_add(r.read_var_i64()?)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "price_overflow"))?;
                let low = open
                    .checked_add(r.read_var_i64()?)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "price_overflow"))?;
                let close = open
                    .checked_add(r.read_var_i64()?)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "price_overflow"))?;
                let volume = r.read_var_i64()?;
                bars.push(Bar {
                    instrument,
                    open,
                    high,
                    low,
                    close,
                    volume,
                });
            }
            batches.push((at, bars));
        }
        Ok(Some(PreparedDay {
            day,
            selected,
            day_keys,
            batches,
        }))
    }

    pub(super) fn verify_footer(self) -> io::Result<()> {
        if self.remaining != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "cache_unconsumed_days",
            ));
        }
        self.reader.verify_footer()
    }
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
