use super::options::{OptionQueue, OptionWriter};
use super::{ArchiveClient, MarketArchiveSettings, Result, connect, normalize};
use crate::runtime::millis;
use chrono::NaiveDate;
use nivra_store::market_archive::{write_feed_quotes, write_quotes};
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
        // WAL with FULL sync makes each commit durable with one log fsync
        // instead of the rollback journal's three.
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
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
            .query_row(
                "SELECT id,raw FROM batches ORDER BY id LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    fn remove(&self, id: i64) -> Result<()> {
        self.0.execute("DELETE FROM batches WHERE id=?1", [id])?;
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

        let first = self
            .spool
            .lock()
            .map_err(|_| "archive_spool_unavailable")?
            .first()?;
        let Some((id, raw)) = first else {
            return Ok(Replay::Empty);
        };
        match sink.write(&raw) {
            WriteResult::Unavailable => return Ok(Replay::Unavailable),
            WriteResult::Stored => {}
            WriteResult::Invalid => {
                dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.spool
            .lock()
            .map_err(|_| "archive_spool_unavailable")?
            .remove(id)?;
        Ok(Replay::Progress)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spool_recovers_fifo_and_refuses_work_past_its_disk_bound() {
        #[derive(Default)]
        struct FakeSink {
            online: bool,
            committed: Vec<String>,
        }
        impl Sink for FakeSink {
            fn write(&mut self, raw: &str) -> WriteResult {
                if !self.online {
                    return WriteResult::Unavailable;
                }
                self.committed.push(raw.to_owned());
                WriteResult::Stored
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SPOOL_NAME);
        let batches = ["a".repeat(3500), "b".repeat(3500), "c".repeat(9000)];
        let mut sink = FakeSink::default();
        let dropped = AtomicU64::new(0);
        let mut spool = Spool::open(&path, 4).unwrap();
        // One drained batch commits in order; the receipt past the disk bound
        // is refused alone and the ones that fit are still staged.
        assert_eq!(spool.push_all(&batches), 2);
        assert!(spool.push("d".repeat(9000).as_str()).is_err());
        let disk = |suffix: &str| {
            let mut file = path.clone().into_os_string();
            file.push(suffix);
            fs::metadata(file).map_or(0, |meta| meta.len())
        };
        assert!(disk("") + disk("-wal") <= 4 * u64::from(PAGE_BYTES) + u64::from(WAL_LIMIT_BYTES));
        // A crash before any checkpoint loses nothing that was committed.
        std::mem::forget(spool);

        let (report_prior, _) = mpsc::channel();
        let spool = Arc::new(Mutex::new(Spool::open(&path, 4).unwrap()));
        let mut capture = Capture {
            spool: spool.clone(),
            prior: None,
            backlog: VecDeque::new(),
            report_prior,
        };
        assert!(matches!(
            capture.replay(&mut sink, &dropped).unwrap(),
            Replay::Unavailable
        ));
        sink.online = true;
        assert!(matches!(
            capture.replay(&mut sink, &dropped).unwrap(),
            Replay::Progress
        ));
        spool.lock().unwrap().push("later").unwrap();
        while matches!(
            capture.replay(&mut sink, &dropped).unwrap(),
            Replay::Progress
        ) {}
        assert_eq!(sink.committed, [&batches[0], &batches[1], "later"]);
        assert!(spool.lock().unwrap().first().unwrap().is_none());
    }

    #[test]
    fn missing_historical_book_does_not_block_capture_after_an_invalid_batch() -> Result<()> {
        struct FakeSink;
        impl Sink for FakeSink {
            fn write(&mut self, raw: &str) -> WriteResult {
                if raw == "invalid" {
                    WriteResult::Invalid
                } else {
                    WriteResult::Stored
                }
            }
        }

        let directory = tempfile::tempdir()?;
        let earlier = directory.path().join("2026-10-16");
        fs::create_dir(&earlier)?;
        let path = earlier.join(SPOOL_NAME);
        Spool::open(&path, SPOOL_PAGES)?.push("invalid")?;
        let current = Spool::open(&directory.path().join(SPOOL_NAME), SPOOL_PAGES)?;
        current.push("current")?;

        let (report_prior, prior_gaps) = mpsc::channel();
        let spool = Arc::new(Mutex::new(current));
        let mut capture = Capture {
            spool: spool.clone(),
            prior: None,
            backlog: VecDeque::from([path.clone()]),
            report_prior,
        };
        let mut sink = FakeSink;
        let dropped = AtomicU64::new(0);
        for _ in 0..3 {
            assert!(matches!(
                capture.replay(&mut sink, &dropped)?,
                Replay::Progress
            ));
        }
        assert_eq!(prior_gaps.try_recv()?, "2026-10-16".parse()?);
        assert!(!path.exists());
        assert!(spool.lock().unwrap().first()?.is_none());
        Ok(())
    }
}
