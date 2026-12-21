use super::options::{OptionQueue, OptionWriter};
use super::{ArchiveClient, MarketArchiveSettings, Result, connect, normalize};
use crate::runtime::millis;
use chrono::NaiveDate;
use nivra_store::market_archive::{write_feed_quotes, write_feed_quotes_batch, write_quotes};
use rusqlite::{Connection, OptionalExtension};
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const SPOOL_NAME: &str = "archive-spool.sqlite";
const PAGE_BYTES: u32 = 4096;
const SPOOL_PAGES: u32 = 64 * 1024 * 1024 / PAGE_BYTES;
/// The write-ahead log is truncated back to this after each checkpoint, so
/// the spool's disk bound stays the page bound plus one transient log.
const WAL_LIMIT_BYTES: u32 = 4 * 1024 * 1024;
const RETRY_MS: i64 = 5_000;

type PendingUniverse = Arc<Mutex<Option<(NaiveDate, Vec<nivra_core::execution::Instrument>)>>>;

pub(in crate::runtime) struct Writer {
    notify: Option<SyncSender<()>>,
    spool: Arc<Mutex<Spool>>,
    worker: Option<JoinHandle<()>>,
    dropped: Arc<AtomicU64>,
    prior_gaps: Receiver<NaiveDate>,
    pending_universe: PendingUniverse,
    pub(in crate::runtime) options: OptionWriter,
}

impl Writer {
    pub(in crate::runtime) fn start(
        directory: &Path,
        root: &Path,
        settings: MarketArchiveSettings,
    ) -> Result<Self> {
        let path = directory.join(SPOOL_NAME);
        let mut backlog = prior_spools(root);
        backlog.retain(|prior| prior != &path);
        let spool = Arc::new(Mutex::new(Spool::open(&path, SPOOL_PAGES)?));
        fs::File::open(directory)?.sync_all()?;
        let worker_spool = spool.clone();
        let (notify, notified) = mpsc::sync_channel(1);
        let (options, mut option_queue) = OptionQueue::channel(notify.clone());
        let (report_prior, prior_gaps) = mpsc::channel();
        let dropped = Arc::new(AtomicU64::new(0));
        let worker_dropped = dropped.clone();
        let pending_universe = Arc::new(Mutex::new(None));
        let worker_universe = pending_universe.clone();
        let worker = thread::Builder::new()
            .name("market-archive".into())
            .spawn(move || {
                let mut sink = ArchiveSink { settings, db: None };
                let start = Instant::now();
                let mut retry_at = 0;
                let mut universe_retry_at = 0;
                let mut capture = Capture {
                    spool: worker_spool,
                    prior: None,
                    backlog,
                    report_prior,
                };
                loop {
                    let now = start.elapsed().as_millis() as i64;
                    let universe_progress =
                        flush_universe(&worker_universe, &mut sink, now, &mut universe_retry_at);
                    let option_progress = option_queue.flush(&mut sink, now);
                    if now >= retry_at {
                        match capture.replay(&mut sink, &worker_dropped) {
                            Ok(Replay::Progress) => continue,
                            Ok(Replay::Empty) => {}
                            Ok(Replay::Unavailable) | Err(_) => retry_at = now + RETRY_MS,
                        }
                    }
                    if universe_progress || option_progress {
                        continue;
                    }
                    if let Err(mpsc::RecvTimeoutError::Disconnected) =
                        notified.recv_timeout(Duration::from_millis(250))
                    {
                        break;
                    }
                }
            })?;
        Ok(Self {
            notify: Some(notify),
            spool,
            worker: Some(worker),
            dropped,
            prior_gaps,
            pending_universe,
            options,
        })
    }

    pub(in crate::runtime) fn offer_universe(
        &self,
        session: NaiveDate,
        instruments: Vec<nivra_core::execution::Instrument>,
    ) {
        if let Ok(mut slot) = self.pending_universe.lock() {
            *slot = Some((session, instruments));
        }
        if let Some(notify) = &self.notify {
            let _ = notify.try_send(());
        }
    }

    /// Commit the original bytes of every receipt, in order and in one
    /// durable transaction, before the ledger can publish a reference to any
    /// of them. Returns how many were staged; the caller records an explicit
    /// gap for the rest, so a refusal is never a silent worker drop. The
    /// worker holds the spool lock only while it reads or deletes a row.
    pub(in crate::runtime) fn stage_batch(&self, raws: &[impl AsRef<str>]) -> Result<usize> {
        let Some(notify) = &self.notify else {
            return Err("archive_capture_stopped".into());
        };
        if raws.is_empty() {
            return Ok(0);
        }
        let staged = self
            .spool
            .lock()
            .map_err(|_| "archive_spool_unavailable")?
            .push_all(raws);
        if matches!(
            notify.try_send(()),
            Err(mpsc::TrySendError::Disconnected(()))
        ) {
            return Err("archive_capture_stopped".into());
        }
        Ok(staged)
    }

    pub(in crate::runtime) fn take_dropped(&self) -> u64 {
        self.dropped.swap(0, Ordering::Relaxed)
    }

    pub(in crate::runtime) fn restore_dropped(&self, dropped: u64) {
        self.dropped.fetch_add(dropped, Ordering::Relaxed);
    }

    pub(in crate::runtime) fn prior_gaps(&self) -> impl Iterator<Item = NaiveDate> + '_ {
        self.prior_gaps.try_iter()
    }

    pub(in crate::runtime) fn stop(&mut self) {
        self.options.stop();
        self.notify.take();
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn prior_spools(root: &Path) -> VecDeque<PathBuf> {
    let Ok(dirs) = fs::read_dir(root) else {
        return VecDeque::new();
    };
    let mut paths = dirs
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.parse::<chrono::NaiveDate>().is_ok())
        })
        .map(|entry| entry.path().join(SPOOL_NAME))
        .filter(|path| path.is_file())
        .collect::<Vec<_>>();
    paths.sort();
    paths.into()
}

struct Spool(Connection);

impl Spool {
    fn open(path: &Path, pages: u32) -> Result<Self> {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        let db = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        // WAL with NORMAL sync is crash-safe against process exit while
        // avoiding a synchronous EBS fsync on every pushed market-feed frame
        // (the paper book ledger retains synchronous=FULL).
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA busy_timeout=5000; PRAGMA cache_size=-2048; PRAGMA temp_store=MEMORY;
            CREATE TABLE IF NOT EXISTS batches(id INTEGER PRIMARY KEY, raw TEXT NOT NULL)",
        )?;
        db.pragma_update(None, "max_page_count", pages)?;
        db.pragma_update(None, "journal_size_limit", WAL_LIMIT_BYTES)?;
        Ok(Self(db))
    }

    fn push(&self, raw: &str) -> Result<()> {
        self.0
            .prepare("INSERT INTO batches(raw) VALUES(?1)")?
            .execute([raw])?;
        Ok(())
    }

    /// Stage receipts in order in one transaction. A batch the disk bound
    /// refuses is retried one receipt at a time, so the receipts that fit are
    /// still staged exactly as a lone receipt always was.
    fn push_all(&mut self, raws: &[impl AsRef<str>]) -> usize {
        let whole = (|| -> rusqlite::Result<()> {
            let tx = self.0.transaction()?;
            {
                let mut insert = tx.prepare("INSERT INTO batches(raw) VALUES(?1)")?;
                for raw in raws {
                    insert.execute([raw.as_ref()])?;
                }
            }
            tx.commit()
        })();
        match whole {
            Ok(()) => raws.len(),
            Err(_) => raws
                .iter()
                .filter(|raw| self.push(raw.as_ref()).is_ok())
                .count(),
        }
    }

    fn first(&self) -> Result<Option<(i64, String)>> {
        Ok(self
            .0
            .prepare("SELECT id,raw FROM batches ORDER BY id LIMIT 1")?
            .query_row([], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?)
    }

    fn peek_batch(&self, limit: usize) -> Result<Vec<(i64, String)>> {
        let mut stmt = self
            .0
            .prepare("SELECT id,raw FROM batches ORDER BY id LIMIT ?1")?;
        let rows = stmt.query_map([limit as i64], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    fn remove(&self, id: i64) -> Result<()> {
        self.0
            .prepare("DELETE FROM batches WHERE id=?1")?
            .execute([id])?;
        Ok(())
    }

    fn remove_up_to(&self, max_id: i64) -> Result<()> {
        self.0
            .prepare("DELETE FROM batches WHERE id<=?1")?
            .execute([max_id])?;
        Ok(())
    }
}

enum WriteResult {
    Stored,
    Invalid,
    Unavailable,
}

trait Sink {
    fn write(&mut self, raw: &str) -> WriteResult;

    /// Process a batch of spooled envelopes in order, stopping at the first
    /// `Unavailable` result and returning one `WriteResult` per processed item.
    fn write_batch(&mut self, raws: &[String]) -> Vec<WriteResult> {
        let mut results = Vec::with_capacity(raws.len());
        for raw in raws {
            let res = self.write(raw);
            let stop = matches!(res, WriteResult::Unavailable);
            results.push(res);
            if stop {
                break;
            }
        }
        results
    }
}

pub(super) struct ArchiveSink {
    settings: MarketArchiveSettings,
    db: Option<ArchiveClient>,
}

impl ArchiveSink {
    pub(super) fn connection(&mut self) -> Result<&mut ArchiveClient> {
        if self.db.is_none() {
            self.db = Some(connect(&self.settings)?);
        }
        Ok(self.db.as_mut().expect("archive connection"))
    }

    pub(super) fn disconnect(&mut self) {
        self.db = None;
    }
}

fn flush_universe(
    pending: &Mutex<Option<(NaiveDate, Vec<nivra_core::execution::Instrument>)>>,
    sink: &mut ArchiveSink,
    now: i64,
    retry_at: &mut i64,
) -> bool {
    if now < *retry_at {
        return false;
    }
    let item = pending.lock().ok().and_then(|mut slot| slot.take());
    let Some((session, instruments)) = item else {
        return false;
    };
    let result = sink.connection().and_then(|db| {
        nivra_store::market_archive::write_session_universe(db, session, &instruments)
    });
    match result {
        Ok(_) => true,
        Err(error) => {
            let code = crate::runtime::failure_code(error.as_ref());
            eprintln!("universe_archive_write_failed reason={code}");
            if nivra_store::market_archive::is_connection_error(error.as_ref()) {
                sink.disconnect();
            }
            let permanent = nivra_store::market_archive::invalid_quote_write(error.as_ref())
                || matches!(
                    code.as_str(),
                    "archive_session_universe_conflict" | "archive_session_universe_invalid"
                );
            if !permanent {
                if let Ok(mut slot) = pending.lock()
                    && slot.is_none()
                {
                    *slot = Some((session, instruments));
                }
                *retry_at = now + RETRY_MS;
            }
            false
        }
    }
}

impl Sink for ArchiveSink {
    /// A REST response and a pushed frame share the spool and this worker;
    /// only the source field decides which table the receipt lands in.
    fn write(&mut self, raw: &str) -> WriteResult {
        let Ok(batch) = normalize::capture(raw) else {
            return WriteResult::Invalid;
        };
        let Ok(db) = self.connection() else {
            return WriteResult::Unavailable;
        };
        let written = match &batch {
            normalize::Captured::Quotes(batch) => write_quotes(db, batch),
            normalize::Captured::Feed(batch) => write_feed_quotes(db, batch),
        };
        match written {
            Ok(_) => WriteResult::Stored,
            Err(error) if nivra_store::market_archive::invalid_quote_write(error.as_ref()) => {
                WriteResult::Invalid
            }
            Err(_) => {
                self.db = None;
                WriteResult::Unavailable
            }
        }
    }

    fn write_batch(&mut self, raws: &[String]) -> Vec<WriteResult> {
        let mut results = Vec::with_capacity(raws.len());
        let mut parsed: Vec<Option<normalize::Captured<'_>>> = Vec::with_capacity(raws.len());
        for raw in raws {
            parsed.push(normalize::capture(raw).ok());
        }
        let mut idx = 0;
        while idx < parsed.len() {
            match &parsed[idx] {
                None => {
                    results.push(WriteResult::Invalid);
                    idx += 1;
                }
                Some(normalize::Captured::Quotes(_)) => {
                    let res = self.write(&raws[idx]);
                    let stop = matches!(res, WriteResult::Unavailable);
                    results.push(res);
                    idx += 1;
                    if stop {
                        break;
                    }
                }
                Some(normalize::Captured::Feed(_)) => {
                    let start = idx;
                    while idx < parsed.len()
                        && matches!(parsed[idx], Some(normalize::Captured::Feed(_)))
                    {
                        idx += 1;
                    }
                    let feed_refs: Vec<_> = parsed[start..idx]
                        .iter()
                        .filter_map(|item| match item {
                            Some(normalize::Captured::Feed(batch)) => Some(batch),
                            _ => None,
                        })
                        .collect();
                    let batch_outcome = self
                        .connection()
                        .and_then(|db| write_feed_quotes_batch(db, &feed_refs));
                    match batch_outcome {
                        Ok(_) => {
                            for _ in start..idx {
                                results.push(WriteResult::Stored);
                            }
                        }
                        Err(_) => {
                            // Fall back to one-by-one writes so a single bad
                            // frame never drops valid siblings in the batch.
                            self.db = None;
                            let mut stopped = false;
                            for raw in &raws[start..idx] {
                                let res = self.write(raw);
                                let stop = matches!(res, WriteResult::Unavailable);
                                results.push(res);
                                if stop {
                                    stopped = true;
                                    break;
                                }
                            }
                            if stopped {
                                break;
                            }
                        }
                    }
                }
            }
        }
        results
    }
}

enum Replay {
    Progress,
    Empty,
    Unavailable,
}

struct Capture {
    spool: Arc<Mutex<Spool>>,
    prior: Option<Spool>,
    backlog: VecDeque<PathBuf>,
    report_prior: Sender<NaiveDate>,
}

impl Capture {
    fn replay(&mut self, sink: &mut impl Sink, dropped: &AtomicU64) -> Result<Replay> {
        if let Some(path) = self.backlog.front() {
            if self.prior.is_none() {
                self.prior = Some(Spool::open(path, SPOOL_PAGES)?);
            }
            let spool = self.prior.as_ref().expect("open prior archive spool");
            let Some((id, raw)) = spool.first()? else {
                // Closing the last connection checkpoints and removes the log.
                self.prior = None;
                fs::remove_file(path)?;
                for suffix in ["-wal", "-shm"] {
                    let mut sibling = path.clone().into_os_string();
                    sibling.push(suffix);
                    match fs::remove_file(sibling) {
                        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                            return Err(error.into());
                        }
                        _ => {}
                    }
                }
                self.backlog.pop_front();
                return Ok(Replay::Progress);
            };
            match sink.write(&raw) {
                WriteResult::Unavailable => return Ok(Replay::Unavailable),
                WriteResult::Stored => {}
                WriteResult::Invalid => {
                    record_prior_gap(path)?;
                    if let Some(session) = path
                        .parent()
                        .and_then(Path::file_name)
                        .and_then(|name| name.to_str())
                        .and_then(|name| name.parse().ok())
                    {
                        let _ = self.report_prior.send(session);
                    }
                }
            }
            spool.remove(id)?;
            return Ok(Replay::Progress);
        }

        let batch = self
            .spool
            .lock()
            .map_err(|_| "archive_spool_unavailable")?
            .peek_batch(32)?;
        if batch.is_empty() {
            return Ok(Replay::Empty);
        }
        let raws: Vec<String> = batch.iter().map(|(_, raw)| raw.clone()).collect();
        let outcomes = sink.write_batch(&raws);
        let mut last_done: Option<i64> = None;
        let mut unavailable = false;
        for ((id, _), outcome) in batch.into_iter().zip(outcomes) {
            match outcome {
                WriteResult::Unavailable => {
                    unavailable = true;
                    break;
                }
                WriteResult::Stored => {
                    last_done = Some(id);
                }
                WriteResult::Invalid => {
                    dropped.fetch_add(1, Ordering::Relaxed);
                    last_done = Some(id);
                }
            }
        }
        if let Some(max_id) = last_done {
            self.spool
                .lock()
                .map_err(|_| "archive_spool_unavailable")?
                .remove_up_to(max_id)?;
            return Ok(Replay::Progress);
        }
        if unavailable {
            return Ok(Replay::Unavailable);
        }
        Ok(Replay::Empty)
    }
}

fn record_prior_gap(spool: &Path) -> Result<()> {
    let book = spool.with_file_name("paper.sqlite");
    if fs::symlink_metadata(&book).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(());
    }
    let db = Connection::open_with_flags(
        book,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    record_gap(&db, 1)
}

pub(in crate::runtime) fn record_gap(db: &Connection, dropped: u64) -> Result<()> {
    db.execute(
        "INSERT INTO ticks(at,receipt,body,event) VALUES(?1,NULL,?2,'archive_gap')",
        rusqlite::params![
            millis(),
            serde_json::json!({"dropped_batches":dropped}).to_string()
        ],
    )?;
    Ok(())
}
