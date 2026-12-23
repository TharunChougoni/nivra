//! The autonomous research record: `research/research.sqlite` under the
//! sessions root, outside every dated book, plus immutable blobs under
//! `research/objects/sha256/`. SQLite owns findings, skills, leases, budgets,
//! lane messages and the desk record here; the arena protocol tables live in
//! the same file and are owned by [`crate::research_v3`]. TimescaleDB owns
//! market data. Nothing here holds bulk quotes or account payloads.
use nivra_core::autoresearch::{DayLimits, DaySpend};
use rusqlite::{Connection, OptionalExtension, params};
use std::fs;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

mod control;
mod desk;
mod lanes;
pub use desk::{DeskBasis, DeskGrade};
pub use lanes::{
    DecisionEnd, DecisionState, DeskDecision, JobEnd, JobState, LaneJob, NewDeskDecision,
    NewLaneJob,
};
mod objects;
mod records;
mod scoreboard;
pub use objects::{BackupReport, verify};
pub use records::*;
use records::{FINDING, SKILL, finding_row, skill_row};
pub use scoreboard::SwingShadow;
#[cfg(test)]
mod tests;

const SCHEMA_VERSION: i64 = 8;

/// A bounded snake_case failure code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Error(pub &'static str);
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for Error {}
impl From<rusqlite::Error> for Error {
    fn from(_: rusqlite::Error) -> Self {
        Self("research_store_unavailable")
    }
}
impl From<std::io::Error> for Error {
    fn from(_: std::io::Error) -> Self {
        Self("research_store_io_failed")
    }
}
impl From<serde_json::Error> for Error {
    fn from(_: serde_json::Error) -> Self {
        Self("research_store_record_invalid")
    }
}
pub type Result<T> = std::result::Result<T, Error>;

const SCHEMA: &str = include_str!("research_memory/schema.sql");

/// The open research record.
pub struct Store {
    root: PathBuf,
    db: Connection,
}

/// Put the record in WAL mode. Setting the journal mode does not wait on the
/// busy timeout, so when two first openers race, the second one waits here
/// until the first has set it.
fn wal(db: &Connection) -> Result<()> {
    let deadline = Instant::now() + Duration::from_millis(2_000);
    loop {
        let mode: String = db.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        if mode.eq_ignore_ascii_case("wal") {
            return Ok(());
        }
        match db.pragma_update(None, "journal_mode", "WAL") {
            Ok(()) => return Ok(()),
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Err(error) => return Err(error.into()),
        }
    }
}

impl Store {
    /// Open or create `<root>/research.sqlite` with WAL and foreign keys.
    pub fn open(root: &Path) -> Result<Self> {
        if !root.is_absolute() {
            return Err(Error("research_store_path_invalid"));
        }
        objects::private_dir(root)?;
        let path = root.join("research.sqlite");
        // Two openers may both find it missing; the second finds it created.
        match fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
        {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        let meta = fs::symlink_metadata(&path)?;
        if !meta.is_file() {
            return Err(Error("research_store_path_invalid"));
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let db = Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
                | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(Duration::from_millis(2_000))?;
        wal(&db)?;
        db.pragma_update(None, "foreign_keys", "ON")?;
        db.pragma_update(None, "synchronous", "FULL")?;
        let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(Error("research_store_schema_newer"));
        }
        let mut db = db;
        if (1..SCHEMA_VERSION).contains(&version) {
            snapshot_once(&db, &path)?;
        }
        db.execute_batch(SCHEMA)?;
        // The arena tables import the legacy trial counts first, so dropping
        // the campaign tables below never loses the multiple-testing history.
        crate::research_v3::migrate_v2_to_v3(&mut db)?;
        if (1..SCHEMA_VERSION).contains(&version) {
            migrate_to_v8(&db)?;
        }
        db.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        Ok(Self {
            root: root.to_path_buf(),
            db,
        })
    }

    /// Open an existing record for reading only: no create, no migration,
    /// no writes. The dashboard reads it this way.
    pub fn open_read_only(root: &Path) -> Result<Self> {
        let path = root.join("research.sqlite");
        if !root.is_absolute() || !fs::symlink_metadata(&path)?.is_file() {
            return Err(Error("research_store_path_invalid"));
        }
        let db = Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
                | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(Duration::from_millis(500))?;
        db.pragma_update(None, "query_only", true)?;
        let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version != SCHEMA_VERSION {
            return Err(Error("research_store_schema_mismatch"));
        }
        Ok(Self {
            root: root.to_path_buf(),
            db,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn into_connection(self) -> Connection {
        self.db
    }

    /// Store `bytes` as an immutable object and return its digest.
    pub fn put_object(&self, bytes: &[u8]) -> Result<String> {
        objects::put(&self.root, bytes)
    }

    /// Read an object back, verifying its digest.
    pub fn object(&self, sha256: &str) -> Result<Vec<u8>> {
        objects::get(&self.root, sha256)
    }

    /// An immutable finding about an arena candidate, idea or family, or an
    /// unattached research observation. It never sets a score.
    pub fn record_finding(&mut self, new: &NewFinding<'_>) -> Result<Finding> {
        self.db.execute(
            "INSERT INTO finding(arena,candidate_id,idea_id,family,kind,claim,scope,counterevidence,next_test,evidence_digest,created_at_ms)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
            params![
                new.arena,
                new.candidate_id,
                new.idea_id,
                new.family,
                new.kind,
                new.claim,
                new.scope,
                new.counterevidence,
                new.next_test,
                new.evidence_digest,
                new.now
            ],
        )?;
        let id = self.db.last_insert_rowid();
        Ok(self
            .db
            .query_row(&format!("{FINDING} WHERE id=?1"), [id], finding_row)?)
    }

    pub fn finding(&self, id: i64) -> Result<Option<Finding>> {
        Ok(self
            .db
            .query_row(&format!("{FINDING} WHERE id=?1"), [id], finding_row)
            .optional()?)
    }

    /// Newest-first findings, optionally for one arena or one family, paged
    /// by `before_id`.
    pub fn findings(&self, query: &FindingQuery<'_>) -> Result<Vec<Finding>> {
        let mut statement = self.db.prepare(&format!(
            "{FINDING} WHERE (?1 IS NULL OR arena=?1) AND (?2 IS NULL OR family=?2)
             AND (?3 IS NULL OR candidate_id=?3) AND (?4 IS NULL OR id<?4)
             AND (?5 IS NULL OR kind=?5) ORDER BY id DESC LIMIT ?6"
        ))?;
        Ok(statement
            .query_map(
                params![
                    query.arena,
                    query.family,
                    query.candidate_id,
                    query.before_id,
                    query.kind,
                    query.limit as i64
                ],
                finding_row,
            )?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Whether a finding of `kind` already names this candidate.
    pub fn has_finding(&self, candidate_id: i64, kind: &str) -> Result<bool> {
        Ok(self
            .db
            .prepare("SELECT 1 FROM finding WHERE candidate_id=?1 AND kind=?2")?
            .exists(params![candidate_id, kind])?)
    }
}

/// The campaign record before the arena protocol: its tables are dropped
/// after `research_v3` imported their trial counts, and findings keep their
/// ids (approved skills cite them) without the legacy links.
const LEGACY_TABLES: [&str; 13] = [
    "cell",
    "holdout_report",
    "quote_draft",
    "replay_exposure",
    "strategy_shadow_session",
    "strategy_shadow_window",
    "research_funnel",
    "night_idea",
    "qualification",
    "attempt",
    "experiment",
    "idea",
    "campaign",
];

/// Keep a consistent SQLite copy (committed WAL pages included) of a record
/// from before the arena protocol, once. An existing copy is never replaced.
fn snapshot_once(db: &Connection, path: &Path) -> Result<()> {
    let mut name = path.as_os_str().to_os_string();
    name.push(".pre-arena");
    let backup = PathBuf::from(name);
    match fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&backup)
    {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    db.execute(
        "VACUUM INTO ?1",
        [backup
            .to_str()
            .ok_or(Error("research_store_path_invalid"))?],
    )?;
    Ok(())
}

fn migrate_to_v8(db: &Connection) -> Result<()> {
    migrate_to_v7(db)?;
    add_column(
        db,
        "reservation",
        "actual_calls",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    add_column(
        db,
        "reservation",
        "actual_usd_micros",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    Ok(())
}

fn migrate_to_v7(db: &Connection) -> Result<()> {
    add_column(db, "desk_decision", "incumbent", "TEXT")?;
    db.pragma_update(None, "foreign_keys", "OFF")?;
    let mut batch = String::from("BEGIN IMMEDIATE;");
    let legacy_finding = db
        .prepare("SELECT 1 FROM pragma_table_info('finding') WHERE name='experiment_id'")?
        .exists([])?;
    if legacy_finding {
        batch.push_str(
            "CREATE TABLE finding_v7(
               id INTEGER PRIMARY KEY, arena TEXT, candidate_id INTEGER, idea_id INTEGER,
               family INTEGER,
               kind TEXT NOT NULL CHECK(kind IN ('positive','negative','inconclusive','procedure')),
               claim TEXT NOT NULL, scope TEXT NOT NULL, counterevidence TEXT NOT NULL,
               next_test TEXT NOT NULL, evidence_digest TEXT, created_at_ms INTEGER NOT NULL);
             INSERT INTO finding_v7(id,kind,claim,scope,counterevidence,next_test,evidence_digest,created_at_ms)
               SELECT id,kind,claim,scope,counterevidence,next_test,evidence_digest,created_at_ms FROM finding;
             DROP TABLE finding;
             ALTER TABLE finding_v7 RENAME TO finding;",
        );
    }
    for table in LEGACY_TABLES {
        batch.push_str(&format!("DROP TABLE IF EXISTS {table};"));
    }
    batch.push_str("COMMIT;");
    let result = db.execute_batch(&batch);
    let fk_on = db.pragma_update(None, "foreign_keys", "ON");
    result?;
    fk_on?;
    Ok(())
}

fn add_column(db: &Connection, table: &str, column: &str, ty: &str) -> Result<()> {
    let has = db
        .prepare("SELECT 1 FROM pragma_table_info(?1) WHERE name=?2")?
        .exists([table, column])?;
    if !has {
        db.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {ty}"))?;
    }
    Ok(())
}
