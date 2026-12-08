//! File identity stamps and the per-pass read caches keyed by them. A stamp
//! changes when its file is written, replaced or removed, so a reader keyed
//! by stamps parses again only after a change.
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// Device, inode, length and modification time of one file: what its
/// content depends on. The change time is left out because opening a store
/// resets its mode, which moves the change time without changing a byte.
/// An atomic replace gives a new inode; a directory's time moves when an
/// entry is added, removed or renamed in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FileStamp {
    identity: (u64, u64),
    len: u64,
    modified: (i64, i64),
}

impl FileStamp {
    /// The stamp of `path`, `None` when it is absent. Any other failure is an
    /// error so the caller reads afresh rather than trust a guess.
    pub(crate) fn of(path: &Path) -> std::io::Result<Option<Self>> {
        match std::fs::metadata(path) {
            Ok(metadata) => Ok(Some(Self {
                identity: (metadata.dev(), metadata.ino()),
                len: metadata.len(),
                modified: (metadata.mtime(), metadata.mtime_nsec()),
            })),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// A SQLite database's stamp: the main file and its write-ahead log,
    /// where committed pages wait before a checkpoint.
    pub(crate) fn sqlite(path: &Path) -> Option<[Option<Self>; 2]> {
        let mut wal = path.as_os_str().to_owned();
        wal.push("-wal");
        Some([Self::of(path).ok()?, Self::of(Path::new(&wal)).ok()?])
    }
}

/// One value and the key it was read under. The key names everything the
/// value depends on: file stamps, the date, the settings.
pub(crate) struct Cached<K, V> {
    entry: Option<(K, V)>,
}

impl<K, V> Default for Cached<K, V> {
    fn default() -> Self {
        Self { entry: None }
    }
}

impl<K: PartialEq, V: Clone> Cached<K, V> {
    /// The value read under `key`, reading it with `read` when the key
    /// changed. A `None` key, such as a stamp that could not be taken, always
    /// reads and keeps nothing.
    pub(crate) fn get(&mut self, key: Option<K>, read: impl FnOnce() -> V) -> V {
        let Some(key) = key else {
            self.entry = None;
            return read();
        };
        match &self.entry {
            Some((held, value)) if *held == key => value.clone(),
            _ => {
                let value = read();
                self.entry = Some((key, value.clone()));
                value
            }
        }
    }
}
