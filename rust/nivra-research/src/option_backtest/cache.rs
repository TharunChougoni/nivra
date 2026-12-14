//! Compact, immutable on-disk session cache for `option_backtest`.
//!
//! Keyed by `(format version, release name, manifest_sha256, underlying,
//! strikes_near, exact ordered session-expiry list)` and protected by a
//! trailing SHA-256 over the entire header and body. Writes go to a unique
//! temp file and rename atomically only after every session completes cleanly.
//! Reads stream one session at a time with bounded memory and verify the
//! trailing SHA-256 before finishing; any corrupt or truncated file is removed
//! so the caller transparently falls back to PostgreSQL.

use chrono::{Datelike, NaiveDate};
use nivra_core::{hash::hex_encode, quant::OptionKind};
use nivra_store::market_archive::research_history::{
    HistoryIndexBar, HistoryOptionBar, HistoryOptionContract, OptionSessionData, OptionSessionRef,
    ReleaseInfo,
};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

const MAGIC: &[u8; 8] = b"NVOBC001";
const IO_BUF_BYTES: usize = 256 * 1024;
const MAX_CACHE_FILES: usize = 8;
const MAX_CONTRACTS_PER_SESSION: usize = 10_000;
const MAX_INDEX_BARS_PER_SESSION: usize = 4_096;
const MAX_OPTION_BARS_PER_SESSION: usize = 2_000_000;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Resolve the cache directory, or `None` if explicitly disabled via env.
pub(super) fn cache_dir() -> Option<PathBuf> {
    match std::env::var_os("NIVRA_OPTION_BACKTEST_CACHE_DIR") {
        Some(val) if val.is_empty() || val == "off" || val == "0" => None,
        Some(val) => Some(PathBuf::from(val)),
        None => Some(std::env::temp_dir().join("nivra-option-backtest-cache")),
    }
}

/// Cryptographic key for one exact release, underlying, strike band, and
/// ordered list of usable `(session, expiry)` pairs.
pub(super) fn cache_key(
    release: &ReleaseInfo,
    underlying: &str,
    strikes_near: i64,
    chosen: &[OptionSessionRef],
) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(MAGIC);
    hash.update((release.name.len() as u64).to_le_bytes());
    hash.update(release.name.as_bytes());
    hash.update((release.manifest_sha256.len() as u64).to_le_bytes());
    hash.update(release.manifest_sha256.as_bytes());
    hash.update((underlying.len() as u64).to_le_bytes());
    hash.update(underlying.as_bytes());
    hash.update(strikes_near.to_le_bytes());
    hash.update((chosen.len() as u64).to_le_bytes());
    for s in chosen {
        hash.update(s.session.num_days_from_ce().to_le_bytes());
        hash.update(s.expiry.num_days_from_ce().to_le_bytes());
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

    fn write_u8(&mut self, v: u8) -> io::Result<()> {
        self.write_all(&[v])
    }

    fn write_u32(&mut self, v: u32) -> io::Result<()> {
        self.write_all(&v.to_le_bytes())
    }

    fn write_i32(&mut self, v: i32) -> io::Result<()> {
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
    expected_sessions: usize,
    written_sessions: usize,
    writer: Option<HashWriter<BufWriter<File>>>,
    committed: bool,
}

impl CacheWriter {
    pub(super) fn create(dir: &Path, key: &[u8; 32], expected_sessions: usize) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let final_path = cache_path(dir, key);
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = dir.join(format!(
            "{}.{}.{}.tmp",
            hex_encode(key),
            std::process::id(),
            seq
        ));
        let file = File::create(&tmp_path)?;
        let mut writer = HashWriter::new(BufWriter::with_capacity(IO_BUF_BYTES, file));
        writer.write_all(MAGIC)?;
        writer.write_all(key)?;
        writer.write_u64(expected_sessions as u64)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            tmp_path,
            final_path,
            expected_sessions,
            written_sessions: 0,
            writer: Some(writer),
            committed: false,
        })
    }

    pub(super) fn write_session(&mut self, data: &OptionSessionData) -> io::Result<()> {
        let Some(w) = self.writer.as_mut() else {
            return Err(io::Error::other("cache_writer_closed"));
        };
        w.write_i32(data.session.session.num_days_from_ce())?;
        w.write_i32(data.session.expiry.num_days_from_ce())?;
        w.write_u32(data.lot_size)?;

        w.write_var_u64(data.contracts.len() as u64)?;
        for c in &data.contracts {
            w.write_i32(c.contract_id)?;
            w.write_var_i64(c.strike_paise)?;
            w.write_u8(match c.kind {
                OptionKind::Call => 0,
                OptionKind::Put => 1,
            })?;
        }

        w.write_var_u64(data.index_bars.len() as u64)?;
        let mut prev_ms = 0i64;
        for b in &data.index_bars {
            w.write_var_i64(b.bar_ms.wrapping_sub(prev_ms))?;
            prev_ms = b.bar_ms;
            w.write_var_i64(b.open)?;
            w.write_var_i64(b.high.wrapping_sub(b.open))?;
            w.write_var_i64(b.open.wrapping_sub(b.low))?;
            w.write_var_i64(b.close.wrapping_sub(b.open))?;
        }

        w.write_var_u64(data.bars.len() as u64)?;
        let mut prev_ms = 0i64;
        for b in &data.bars {
            w.write_var_i64(b.bar_ms.wrapping_sub(prev_ms))?;
            prev_ms = b.bar_ms;
            w.write_var_u64(b.contract as u64)?;
            w.write_var_i64(b.open)?;
            w.write_var_i64(b.high.wrapping_sub(b.open))?;
            w.write_var_i64(b.open.wrapping_sub(b.low))?;
            w.write_var_i64(b.close.wrapping_sub(b.open))?;
            w.write_var_i64(b.volume)?;
            match b.oi {
                None => w.write_u8(0)?,
                Some(oi) => {
                    w.write_u8(1)?;
                    w.write_var_i64(oi)?;
                }
            }
        }
        self.written_sessions += 1;
        Ok(())
    }

    pub(super) fn finish(mut self) -> io::Result<PathBuf> {
        if self.written_sessions != self.expected_sessions {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "cache_session_count_mismatch",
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
        Ok(self.final_path.clone())
    }
}

impl Drop for CacheWriter {
    fn drop(&mut self) {
        if !self.committed {
            self.writer = None;
            let _ = fs::remove_file(&self.tmp_path);
        }
    }
}

fn prune_old_files(dir: &Path, keep: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path == keep || path.extension().and_then(|e| e.to_str()) != Some("bin") {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        files.push((modified, path));
    }
    if files.len() < MAX_CACHE_FILES {
        return;
    }
    // Keep newest `MAX_CACHE_FILES - 1` alongside `keep`.
    files.sort_by_key(|b| std::cmp::Reverse(b.0));
    for (_, path) in files.into_iter().skip(MAX_CACHE_FILES - 1) {
        let _ = fs::remove_file(path);
    }
}

pub(super) enum CacheReadError {
    /// Cache file was missing, corrupt, truncated, or mismatched. Caller
    /// removes it and falls back to PostgreSQL.
    Corrupt,
    /// Consumer error (preemption or worker failure) — cache file is intact.
    Consumer(Box<dyn std::error::Error>),
}

/// Stream every session from a verified cache file into `on_session`.
pub(super) fn stream_cached(
    path: &Path,
    key: &[u8; 32],
    release: &ReleaseInfo,
    underlying: &str,
    chosen: &[OptionSessionRef],
    preempted: &dyn Fn() -> bool,
    mut on_session: impl FnMut(OptionSessionData) -> super::Result<()>,
) -> std::result::Result<(), CacheReadError> {
    let file = File::open(path).map_err(|_| CacheReadError::Corrupt)?;
    let mut r = HashReader::new(BufReader::with_capacity(IO_BUF_BYTES, file));

    let mut magic = [0u8; 8];
    r.read_exact(&mut magic)
        .map_err(|_| CacheReadError::Corrupt)?;
    if &magic != MAGIC {
        return Err(CacheReadError::Corrupt);
    }
    let mut stored_key = [0u8; 32];
    r.read_exact(&mut stored_key)
        .map_err(|_| CacheReadError::Corrupt)?;
    if &stored_key != key {
        return Err(CacheReadError::Corrupt);
    }
    let session_count = r.read_u64().map_err(|_| CacheReadError::Corrupt)?;
    if session_count != chosen.len() as u64 {
        return Err(CacheReadError::Corrupt);
    }

    for &expected_ref in chosen {
        if preempted() {
            return Err(CacheReadError::Consumer("decision_preempted".into()));
        }
        let session =
            decode_session(&mut r, release, underlying).map_err(|_| CacheReadError::Corrupt)?;
        if session.session != expected_ref {
            return Err(CacheReadError::Corrupt);
        }
        on_session(session).map_err(CacheReadError::Consumer)?;
    }

    r.verify_footer().map_err(|_| CacheReadError::Corrupt)?;
    Ok(())
}

fn decode_session<R: Read>(
    r: &mut HashReader<R>,
    release: &ReleaseInfo,
    underlying: &str,
) -> io::Result<OptionSessionData> {
    let session_days = r.read_i32()?;
    let expiry_days = r.read_i32()?;
    let session_date = NaiveDate::from_num_days_from_ce_opt(session_days)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid_session_date"))?;
    let expiry_date = NaiveDate::from_num_days_from_ce_opt(expiry_days)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid_expiry_date"))?;
    let lot_size = r.read_u32()?;

    let contract_count = usize::try_from(r.read_var_u64()?)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "contract_count"))?;
    if contract_count > MAX_CONTRACTS_PER_SESSION {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "contract_count"));
    }
    let mut contracts = Vec::with_capacity(contract_count);
    for _ in 0..contract_count {
        let contract_id = r.read_i32()?;
        let strike_paise = r.read_var_i64()?;
        let kind = match r.read_u8()? {
            0 => OptionKind::Call,
            1 => OptionKind::Put,
            _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "option_kind")),
        };
        contracts.push(HistoryOptionContract {
            contract_id,
            strike_paise,
            kind,
        });
    }

    let index_count = usize::try_from(r.read_var_u64()?)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "index_count"))?;
    if index_count > MAX_INDEX_BARS_PER_SESSION {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "index_count"));
    }
    let mut index_bars = Vec::with_capacity(index_count);
    let mut prev_ms = 0i64;
    for _ in 0..index_count {
        let bar_ms = prev_ms.wrapping_add(r.read_var_i64()?);
        prev_ms = bar_ms;
        let open = r.read_var_i64()?;
        let high = open.wrapping_add(r.read_var_i64()?);
        let low = open.wrapping_sub(r.read_var_i64()?);
        let close = open.wrapping_add(r.read_var_i64()?);
        index_bars.push(HistoryIndexBar {
            bar_ms,
            open,
            high,
            low,
            close,
        });
    }

    let bar_count = usize::try_from(r.read_var_u64()?)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bar_count"))?;
    if bar_count > MAX_OPTION_BARS_PER_SESSION {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bar_count"));
    }
    let mut bars = Vec::with_capacity(bar_count);
    let mut prev_ms = 0i64;
    for _ in 0..bar_count {
        let bar_ms = prev_ms.wrapping_add(r.read_var_i64()?);
        prev_ms = bar_ms;
        let contract = usize::try_from(r.read_var_u64()?)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bar_contract"))?;
        if contract >= contract_count {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bar_contract"));
        }
        let open = r.read_var_i64()?;
        let high = open.wrapping_add(r.read_var_i64()?);
        let low = open.wrapping_sub(r.read_var_i64()?);
        let close = open.wrapping_add(r.read_var_i64()?);
        let volume = r.read_var_i64()?;
        let oi = match r.read_u8()? {
            0 => None,
            1 => Some(r.read_var_i64()?),
            _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "bar_oi")),
        };
        bars.push(HistoryOptionBar {
            contract,
            bar_ms,
            open,
            high,
            low,
            close,
            volume,
            oi,
        });
    }

    Ok(OptionSessionData {
        release: release.clone(),
        underlying: underlying.to_owned(),
        session: OptionSessionRef {
            session: session_date,
            expiry: expiry_date,
        },
        lot_size,
        contracts,
        bars,
        index_bars,
    })
}
