//! Process-local cache of the append-only lane journals the dashboard reads.
//! A request parses only the bytes appended since the last one and holds at
//! most the newest `max_bytes` of complete lines. A journal is cached per
//! projection: two routes may read one file into different rows.
use super::*;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Seek;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

/// Total raw line bytes retained across the journal cache. Parsed rows add
/// heap overhead, so this stays well below the process memory budget.
const MAX_CACHE_BYTES: u64 = 16 * 1024 * 1024;
/// Most journal entries kept in the cache, bounding old session files.
const MAX_CACHE_ENTRIES: usize = 16;

/// Identifies one version of a file: an in-place rewrite or a replacement
/// changes it even when the length does not.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, i64),
}

/// Reduces one parsed journal line to the row the route serves.
pub(super) type Project = fn(Value) -> Value;

#[derive(Default)]
pub(super) struct Journal {
    stamp: Option<Stamp>,
    /// File offset just past the last complete line.
    committed: u64,
    /// Complete lines in file order: the projected row (None when the line
    /// is not JSON) and the line's byte length.
    lines: VecDeque<(Option<Value>, u64)>,
    held_bytes: u64,
    /// A final line without its newline yet; it parses only once complete.
    tail: Option<Value>,
    tail_bytes: u64,
    /// The window requested on the last refresh, so a request with a larger
    /// window can reload earlier lines and a smaller one trims the cache.
    window_bytes: u64,
    /// Least-recently-used marker for eviction.
    last_used: u64,
    /// Complete lines older than the held window.
    pub(super) not_loaded: u64,
}

impl Journal {
    /// Rows oldest first, including a complete but unterminated final line.
    pub(super) fn rows(&self) -> impl DoubleEndedIterator<Item = &Value> {
        self.lines
            .iter()
            .filter_map(|(row, _)| row.as_ref())
            .chain(self.tail.as_ref())
    }

    fn retained_bytes(&self) -> u64 {
        self.held_bytes + self.tail_bytes
    }

    fn trim(&mut self, max_bytes: u64) {
        while self.retained_bytes() > max_bytes {
            let Some((_, len)) = self.lines.pop_front() else {
                // The unterminated tail alone is larger than a shrunken
                // window. Drop it rather than exceed the cache budget; a later
                // refresh reloads it from the file if the window grows.
                self.tail = None;
                self.tail_bytes = 0;
                break;
            };
            self.held_bytes -= len;
            self.not_loaded += 1;
        }
    }

    fn refresh(&mut self, path: &Path, max_bytes: u64, project: Project) -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let stamp = Stamp {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mtime: (meta.mtime(), meta.mtime_nsec()),
        };
        if self.stamp == Some(stamp) {
            if max_bytes <= self.window_bytes {
                if max_bytes < self.window_bytes {
                    self.window_bytes = max_bytes;
                    self.trim(max_bytes);
                }
                return Ok(());
            }
            if self.not_loaded == 0 {
                // Every complete line is already held; only the window label
                // grows.
                self.window_bytes = max_bytes;
                return Ok(());
            }
            // A larger window asks for older lines that were trimmed before.
            *self = Self::default();
        }
        let appended = self.stamp.is_some_and(|old| {
            old.dev == stamp.dev
                && old.ino == stamp.ino
                && stamp.len > old.len
                && stamp.len - self.committed <= max_bytes
        });
        let mut mid_line = false;
        if !appended {
            *self = Self::default();
            let start = stamp.len.saturating_sub(max_bytes);
            let complete;
            (complete, mid_line) = count_lines(&mut file, start)?;
            self.not_loaded = complete + u64::from(mid_line);
            self.committed = start;
        }
        file.seek(std::io::SeekFrom::Start(self.committed))?;
        let mut bytes = Vec::new();
        file.take(stamp.len - self.committed)
            .read_to_end(&mut bytes)?;
        let mut rest = bytes.as_slice();
        if mid_line {
            // The window starts mid-line; that line is counted as not loaded.
            let skip = rest
                .iter()
                .position(|b| *b == b'\n')
                .map_or(rest.len(), |i| i + 1);
            self.committed += skip as u64;
            rest = &rest[skip..];
        }
        while let Some(end) = rest.iter().position(|b| *b == b'\n') {
            let row = serde_json::from_slice(&rest[..end]).ok().map(project);
            self.lines.push_back((row, end as u64 + 1));
            self.held_bytes += end as u64 + 1;
            self.committed += end as u64 + 1;
            rest = &rest[end + 1..];
        }
        self.tail = serde_json::from_slice(rest).ok().map(project);
        self.tail_bytes = if self.tail.is_some() {
            rest.len() as u64
        } else {
            0
        };
        self.window_bytes = max_bytes;
        self.trim(max_bytes);
        self.stamp = Some(stamp);
        Ok(())
    }
}

/// Lines that end before `end`, and whether `end` falls inside a line.
fn count_lines(file: &mut std::fs::File, end: u64) -> std::io::Result<(u64, bool)> {
    let mut count = 0;
    let mut last = b'\n';
    let mut buffer = vec![0u8; 64 * 1024];
    let mut reader = Read::take(&mut *file, end);
    loop {
        let n = reader.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        count += buffer[..n].iter().filter(|b| **b == b'\n').count() as u64;
        last = buffer[n - 1];
    }
    Ok((count, last != b'\n'))
}

/// One cached journal: the file and the projection that built its rows. Two
/// routes reading one file into different rows never share parsed lines.
type Key = (PathBuf, usize);

#[derive(Default)]
struct JournalCache {
    entries: BTreeMap<Key, Journal>,
    clock: u64,
}

impl JournalCache {
    /// Split the cache budget across the files of one request so the active
    /// request itself cannot exceed the cache bound. A single-file request
    /// keeps its full requested window; a multi-file request gives each file
    /// a fair share of the budget.
    fn request_windows(files: &[(PathBuf, Project, u64)], max_bytes: u64) -> Vec<u64> {
        let mut windows = Vec::with_capacity(files.len());
        let mut remaining = max_bytes;
        for (index, (_, _, requested)) in files.iter().enumerate() {
            let left = (files.len() - index) as u64;
            let share = remaining / left.max(1);
            let window = (*requested).min(share);
            windows.push(window);
            remaining -= window;
        }
        windows
    }

    fn prune(&mut self, protect: Option<&BTreeSet<Key>>, max_entries: usize, max_bytes: u64) {
        loop {
            let total: u64 = self.entries.values().map(Journal::retained_bytes).sum();
            if self.entries.len() <= max_entries && total <= max_bytes {
                break;
            }
            let victim = self
                .entries
                .iter()
                .filter(|(key, _)| protect.is_none_or(|current| !current.contains(*key)))
                .min_by_key(|(_, journal)| journal.last_used)
                .map(|(key, _)| key.clone());
            let Some(victim) = victim else { break };
            self.entries.remove(&victim);
        }
    }

    fn with_list_limits<R>(
        &mut self,
        files: &[(PathBuf, Project, u64)],
        max_entries: usize,
        max_bytes: u64,
        read: impl FnOnce(&[&Journal]) -> R,
    ) -> std::result::Result<R, &'static str> {
        let windows = Self::request_windows(files, max_bytes);
        let current: BTreeSet<Key> = files
            .iter()
            .map(|(path, project, _)| (path.clone(), *project as usize))
            .collect();
        self.clock = self.clock.wrapping_add(1);
        let tick = self.clock;
        for ((path, project, _), window) in files.iter().zip(windows) {
            let key = (path.clone(), *project as usize);
            match self
                .entries
                .entry(key.clone())
                .or_default()
                .refresh(path, window, *project)
            {
                Ok(()) => {
                    if let Some(journal) = self.entries.get_mut(&key) {
                        journal.last_used = tick;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    self.entries.remove(&key);
                }
                Err(_) => {
                    self.entries.remove(&key);
                    return Err("agent_journal_unavailable");
                }
            }
        }
        self.prune(Some(&current), max_entries, max_bytes);
        let result = {
            let empty = Journal::default();
            let held: Vec<&Journal> = files
                .iter()
                .map(|(path, project, _)| {
                    self.entries
                        .get(&(path.clone(), *project as usize))
                        .unwrap_or(&empty)
                })
                .collect();
            read(&held)
        };
        self.prune(None, max_entries, max_bytes);
        Ok(result)
    }
}

static JOURNALS: Mutex<JournalCache> = Mutex::new(JournalCache {
    entries: BTreeMap::new(),
    clock: 0,
});

/// Refreshes the named journals, each with its own held window, and hands
/// them to `read` under one lock. A missing file reads as an empty journal.
pub(super) fn with_journal_list<R>(
    files: &[(PathBuf, Project, u64)],
    read: impl FnOnce(&[&Journal]) -> R,
) -> std::result::Result<R, &'static str> {
    let mut cache = JOURNALS.lock().map_err(|_| "agent_journal_unavailable")?;
    cache.with_list_limits(files, MAX_CACHE_ENTRIES, MAX_CACHE_BYTES, read)
}

/// [`with_journal_list`] for a fixed set of files that share one window.
pub(super) fn with_journals<const N: usize, R>(
    files: [(PathBuf, Project); N],
    max_bytes: u64,
    read: impl FnOnce([&Journal; N]) -> R,
) -> std::result::Result<R, &'static str> {
    let files = files.map(|(path, project)| (path, project, max_bytes));
    with_journal_list(&files, |held| {
        read(<[&Journal; N]>::try_from(held).expect("one journal per file"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keep(value: Value) -> Value {
        value
    }

    #[test]
    fn journal_cache_evicts_over_entry_and_byte_budgets() {
        let tmp = tempfile::tempdir().unwrap();
        let write = |name: &str, lines: usize, text: &str| {
            let path = tmp.path().join(name);
            let body: String = (0..lines)
                .map(|n| format!("{{\"n\":{n},\"text\":\"{text}\"}}\n"))
                .collect();
            std::fs::write(&path, body).unwrap();
            path
        };
        let a = write("a.ndjson", 3, &"a".repeat(200));
        let b = write("b.ndjson", 3, &"b".repeat(200));
        let c = write("c.ndjson", 1, "small");

        let mut cache = JournalCache::default();
        let entry = |path: &Path, max: u64| (path.to_path_buf(), keep as Project, max);

        // A single file gets its requested window and stays cached.
        cache
            .with_list_limits(&[entry(&a, 2_000)], 2, 1_000, |held| {
                assert_eq!(held[0].rows().count(), 3);
            })
            .unwrap();
        assert_eq!(cache.entries.len(), 1);

        // A second request that pushes total retained bytes over the budget
        // evicts the least-recently-used entry.
        cache
            .with_list_limits(&[entry(&b, 2_000)], 2, 1_000, |held| {
                assert_eq!(held[0].rows().count(), 3);
            })
            .unwrap();
        assert_eq!(cache.entries.len(), 1);
        let keep_key = {
            let project: Project = keep;
            (b.clone(), project as usize)
        };
        assert!(cache.entries.contains_key(&keep_key));
        assert!(
            cache
                .entries
                .values()
                .map(Journal::retained_bytes)
                .sum::<u64>()
                <= 1_000
        );

        // Entry count is capped independently of bytes.
        cache
            .with_list_limits(&[entry(&c, 2_000)], 2, 2_000, |held| {
                assert_eq!(held[0].rows().count(), 1);
            })
            .unwrap();
        cache
            .with_list_limits(&[entry(&a, 2_000)], 2, 2_000, |_| {})
            .unwrap();
        cache
            .with_list_limits(&[entry(&b, 2_000)], 2, 2_000, |_| {})
            .unwrap();
        assert!(cache.entries.len() <= 2);
    }
}
