//! `paper.sqlite` v2: the multi-sleeve paper ledger.
//!
//! Every ledger write runs in one `IMMEDIATE` transaction that loads the
//! book, applies the pure `nivra_core::book` transition, appends the log rows
//! (`fills`, `position_events`, `cash_ledger`, `rollovers`) and rewrites the
//! materialized rows it touched (`positions`, `sleeve_cash`, `risk_latch`,
//! `sleeve_authority`). A load reads only the materialized views, so it costs
//! the open lots and sleeves, not the history. [`BookStore::reconcile_full`]
//! proves the views are their logs.

use chrono::NaiveDate;
use nivra_core::book::{
    AuthorityChange, BookError, BookState, CorporateAction, EventRecord, Fill, FillSide, LatchKind,
    LogEntry, Mark, Opening, OptionsAuthority, Product, RiskLatch, RiskScope, SleeveId,
    SlotSchedule, SwingOrder, SwingOrderState, SwingPlan, reconcile_from_logs,
};
use nivra_core::finance::CostStack;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;

mod rows;
#[cfg(test)]
mod tests;

use rows::{day, parse, signed, text};

const SCHEMA: &str = include_str!("book_store/schema.sql");
const SCHEMA_VERSION: i64 = 2;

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
    fn from(error: rusqlite::Error) -> Self {
        match error.sqlite_error_code() {
            Some(rusqlite::ErrorCode::ConstraintViolation) => Self("book_store_constraint"),
            Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
                Self("book_store_busy")
            }
            _ => Self("book_store_unavailable"),
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(_: std::io::Error) -> Self {
        Self("book_store_io_failed")
    }
}

impl From<BookError> for Error {
    fn from(error: BookError) -> Self {
        Self(error.0)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// What [`BookStore::record_fill`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FillOutcome {
    pub seq: i64,
    pub fee_paise: i64,
    /// The order was already recorded with the same fill; nothing changed.
    pub duplicate: bool,
}

/// What [`BookStore::record_position_event`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventOutcome {
    pub seq: i64,
    pub duplicate: bool,
}

/// What [`BookStore::rollover`] did, or had already done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RolloverOutcome {
    pub seq: i64,
    /// Buy-only proceeds promoted to settled cash.
    pub settled_paise: i64,
    /// Corporate-action records applied on the new session.
    pub events: i64,
    /// The rollover was already recorded; nothing changed.
    pub replayed: bool,
}

/// One mark for one open lot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkUpdate {
    pub sleeve: SleeveId,
    pub product: Product,
    pub symbol: String,
    pub mark: Mark,
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The open paper book.
pub struct BookStore {
    db: Connection,
}

impl BookStore {
    /// Open `path`, creating and funding the book when the file is new. An
    /// existing book must carry the same id and sleeve capitals.
    pub fn create_or_open(
        path: &Path,
        book_id: &str,
        sleeve_capitals: &BTreeMap<SleeveId, i64>,
        initial_session: NaiveDate,
        now_ms: i64,
    ) -> Result<Self> {
        crate::private_path::file_path_ok(path).map_err(|_| Error("book_store_path_invalid"))?;
        if !path.exists() {
            fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path)?;
        }
        if !fs::symlink_metadata(path)?.is_file() {
            return Err(Error("book_store_path_invalid"));
        }
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        let mut db = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
                | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(Duration::from_millis(2_000))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "FULL")?;
        db.pragma_update(None, "foreign_keys", "ON")?;
        db.pragma_update(None, "temp_store", "FILE")?;
        db.pragma_update(None, "cache_size", -4_096_i64)?;
        db.pragma_update(None, "mmap_size", 8_388_608_i64)?;
        init_connection(&mut db, book_id, sleeve_capitals, initial_session, now_ms)?;
        Ok(Self { db })
    }

    fn immediate(&mut self) -> Result<Transaction<'_>> {
        Ok(self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?)
    }

    /// The book from its materialized views.
    pub fn load(&self) -> Result<BookState> {
        load_connection(&self.db)
    }

    /// Close `session` for new fills. Closing twice keeps the first time.
    pub fn close_session(&mut self, session: NaiveDate, now_ms: i64) -> Result<()> {
        close_session_tx(&self.db, session, now_ms)
    }

    /// Append one fill and move its sleeve's lot and cash, once per order.
    /// A repeat of a recorded order with the same fill changes nothing; a
    /// different fill under a recorded order id is refused.
    pub fn record_fill(&mut self, fill: &Fill, costs: &CostStack) -> Result<FillOutcome> {
        let tx = self.immediate()?;
        let outcome = record_fill_tx(&tx, fill, costs)?;
        tx.commit()?;
        Ok(outcome)
    }

    /// Append one position event and move its sleeve's lots and cash, once
    /// per event id.
    pub fn record_position_event(&mut self, record: &EventRecord) -> Result<EventOutcome> {
        let tx = self.immediate()?;
        let outcome = record_position_event_tx(&tx, record)?;
        tx.commit()?;
        Ok(outcome)
    }

    pub fn upsert_latch(&mut self, latch: &RiskLatch) -> Result<()> {
        latch.validate()?;
        rows::write_latch(&self.db, latch)
    }

    /// Remove one latch; `false` when it was not set.
    pub fn clear_latch(
        &mut self,
        scope: RiskScope,
        kind: LatchKind,
        session: Option<NaiveDate>,
    ) -> Result<bool> {
        let removed = self.db.execute(
            "DELETE FROM risk_latch WHERE scope = ?1 AND kind = ?2 AND session = ?3",
            params![
                scope.as_str(),
                kind.as_str(),
                session.map(text).unwrap_or_default()
            ],
        )?;
        Ok(removed == 1)
    }

    pub fn authority(&self) -> Result<OptionsAuthority> {
        rows::authority(&self.db)
    }

    pub fn set_authority(&mut self, authority: OptionsAuthority, now_ms: i64) -> Result<()> {
        rows::write_authority(&self.db, authority, now_ms)
    }

    /// Advance the options authority to `minute` and, when a lot becomes
    /// stuck, latch the options sleeve in the same transaction.
    pub fn advance_options(
        &mut self,
        schedule: &SlotSchedule,
        minute: u32,
        now_ms: i64,
    ) -> Result<AuthorityChange> {
        let tx = self.immediate()?;
        let change = advance_options_tx(&tx, schedule, minute, now_ms)?;
        tx.commit()?;
        Ok(change)
    }

    /// Record marks on open lots; a mark for a closed lot is skipped.
    /// Returns how many lots were marked.
    pub fn checkpoint_marks(&mut self, marks: &[MarkUpdate]) -> Result<usize> {
        let tx = self.immediate()?;
        let marked = checkpoint_marks_tx(&tx, marks)?;
        tx.commit()?;
        Ok(marked)
    }

    /// Add latency counts per log2 µs bucket (`nivra_core::latency`) for one
    /// stage. This is telemetry, written outside every ledger transaction.
    pub fn record_latency_buckets(
        &mut self,
        stage: &str,
        counts: &BTreeMap<u8, u64>,
    ) -> Result<()> {
        let tx = self.db.transaction()?;
        record_latency_tx(&tx, stage, counts)?;
        tx.commit()?;
        Ok(())
    }

    pub fn latency(&self, stage: &str) -> Result<BTreeMap<u8, u64>> {
        latency_connection(&self.db, stage)
    }

    /// Insert a pending plan, or revise one that is still pending.
    pub fn upsert_swing_plan(&mut self, plan: &SwingPlan, now_ms: i64) -> Result<()> {
        plan.validate()?;
        let tx = self.immediate()?;
        let state: Option<String> = tx
            .query_row(
                "SELECT state FROM swing_orders WHERE plan_id = ?1",
                [&plan.plan_id],
                |row| row.get(0),
            )
            .optional()?;
        if state.is_some_and(|state| state != SwingOrderState::Pending.as_str()) {
            return Err(Error("swing_plan_locked"));
        }
        tx.execute(
            "INSERT INTO swing_orders (plan_id, symbol, units, entry_paise, stop_paise,
                 target_paise, valid_until, state, created_ms, updated_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8, ?8)
             ON CONFLICT (plan_id) DO UPDATE SET symbol = ?2, units = ?3, entry_paise = ?4,
                 stop_paise = ?5, target_paise = ?6, valid_until = ?7, updated_ms = ?8",
            params![
                plan.plan_id,
                plan.symbol,
                signed(plan.units)?,
                plan.entry_paise,
                plan.stop_paise,
                plan.target_paise,
                text(plan.valid_until),
                now_ms,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Move a plan forward. Repeating the current state changes nothing.
    pub fn update_swing_order_state(
        &mut self,
        plan_id: &str,
        next: SwingOrderState,
        now_ms: i64,
    ) -> Result<()> {
        let tx = self.immediate()?;
        let state: String = tx
            .query_row(
                "SELECT state FROM swing_orders WHERE plan_id = ?1",
                [plan_id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(Error("swing_plan_unknown"))?;
        let state: SwingOrderState = parse(&state)?;
        if state == next {
            return Ok(());
        }
        if !state.can_move_to(next) {
            return Err(Error("swing_order_transition_invalid"));
        }
        tx.execute(
            "UPDATE swing_orders SET state = ?2, updated_ms = ?3 WHERE plan_id = ?1",
            params![plan_id, next.as_str(), now_ms],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn swing_orders(&self) -> Result<Vec<SwingOrder>> {
        let mut statement = self.db.prepare(
            "SELECT plan_id, symbol, units, entry_paise, stop_paise, target_paise, valid_until,
                    state, updated_ms FROM swing_orders ORDER BY plan_id",
        )?;
        let mut rows = statement.query([])?;
        let mut orders = Vec::new();
        while let Some(row) = rows.next()? {
            orders.push(SwingOrder {
                plan: SwingPlan {
                    plan_id: row.get(0)?,
                    symbol: row.get(1)?,
                    units: u64::try_from(row.get::<_, i64>(2)?)
                        .map_err(|_| Error("book_store_row_invalid"))?,
                    entry_paise: row.get(3)?,
                    stop_paise: row.get(4)?,
                    target_paise: row.get(5)?,
                    valid_until: day(&row.get::<_, String>(6)?)?,
                },
                state: parse(&row.get::<_, String>(7)?)?,
                updated_ms: row.get(8)?,
            });
        }
        Ok(orders)
    }

    /// Replay every log from the opening capital and require the cash
    /// ledger, sleeve cash and lots to match to the paisa and the unit.
    pub fn reconcile_full(&self) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        reconcile_connection(&tx)
    }

    /// Leave closed `from_session` for `to_session`: settle due proceeds,
    /// apply ex-date corporate actions, reset the options authority to a new
    /// idle generation and open `to_session`. Running it again for the same
    /// `from_session` returns the recorded outcome and changes nothing.
    pub fn rollover(
        &mut self,
        from_session: NaiveDate,
        to_session: NaiveDate,
        corporate_actions: &[CorporateAction],
        now_ms: i64,
    ) -> Result<RolloverOutcome> {
        let tx = self.immediate()?;
        let outcome = rollover_tx(&tx, from_session, to_session, corporate_actions, now_ms)?;
        tx.commit()?;
        Ok(outcome)
    }

    /// Write a consistent copy of the book to `dest`, which must not exist.
    pub fn snapshot_to(&self, dest: &Path) -> Result<()> {
        crate::private_path::file_path_ok(dest).map_err(|_| Error("book_store_path_invalid"))?;
        if fs::symlink_metadata(dest).is_ok() {
            return Err(Error("snapshot_exists"));
        }
        let dest_text = dest.to_str().ok_or(Error("book_store_path_invalid"))?;
        self.db.execute("VACUUM INTO ?1", [dest_text])?;
        fs::set_permissions(dest, fs::Permissions::from_mode(0o600))?;
        Ok(())
    }
}

/// Upgrade an existing v2 `fills` table whose CHECK constraint predates
/// `'strategy_exit'`, preserving every row verbatim.
fn ensure_fills_strategy_exit_constraint(tx: &Transaction<'_>) -> Result<()> {
    let ddl: Option<String> = tx
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = 'fills'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let Some(ddl) = ddl else {
        return Ok(());
    };
    if ddl.contains("'strategy_exit'") {
        return Ok(());
    }
    tx.execute_batch(
        "CREATE TABLE fills_v2_upgrade (
            seq INTEGER PRIMARY KEY,
            order_id TEXT NOT NULL UNIQUE CHECK (length(order_id) > 0),
            session TEXT NOT NULL REFERENCES sessions (session),
            sleeve TEXT NOT NULL CHECK (sleeve IN ('options', 'cash_intraday', 'cash_swing')),
            product TEXT NOT NULL CHECK (product IN ('mis', 'cnc', 'nrml')),
            symbol TEXT NOT NULL CHECK (length(symbol) > 0),
            class TEXT NOT NULL CHECK (class IN ('equity', 'etf', 'option')),
            side TEXT NOT NULL CHECK (side IN ('buy', 'sell')),
            units INTEGER NOT NULL CHECK (units > 0),
            price_paise INTEGER NOT NULL CHECK (price_paise > 0),
            fee_paise INTEGER NOT NULL CHECK (fee_paise >= 0),
            cost_stack TEXT NOT NULL REFERENCES cost_stacks (sha256),
            availability TEXT NOT NULL CHECK (availability IN ('settled', 'buy_only')),
            settles_on TEXT,
            exit_reason TEXT CHECK (exit_reason IN (
                'stop', 'target', 'slot_end', 'mis_square_off', 'swing_exit',
                'strategy_exit', 'conversion_unwind', 'expiry_settle', 'operator')),
            at_ms INTEGER NOT NULL,
            CHECK ((sleeve = 'options') = (product = 'nrml')),
            CHECK (sleeve <> 'cash_intraday' OR product IN ('mis', 'cnc')),
            CHECK (sleeve <> 'cash_swing' OR product = 'cnc'),
            CHECK ((availability = 'buy_only') = (settles_on IS NOT NULL)),
            CHECK ((side = 'sell') = (exit_reason IS NOT NULL)),
            CHECK (side = 'sell' OR availability = 'settled')
        ) STRICT;
        INSERT INTO fills_v2_upgrade SELECT * FROM fills;
        DROP TABLE fills;
        ALTER TABLE fills_v2_upgrade RENAME TO fills;",
    )?;
    Ok(())
}

/// Whether `db` carries the v2 `paper.sqlite` schema.
pub fn is_v2(db: &Connection) -> Result<bool> {
    let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    Ok(version == SCHEMA_VERSION)
}

/// Initialize a v2 `paper.sqlite` ledger on an open connection, or validate an
/// existing v2 ledger's `book_id` and sleeve capitals.
pub fn init_connection(
    db: &mut Connection,
    book_id: &str,
    sleeve_capitals: &BTreeMap<SleeveId, i64>,
    initial_session: NaiveDate,
    now_ms: i64,
) -> Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    match version {
        0 => {
            let tables: i64 =
                tx.query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))?;
            if tables != 0 {
                return Err(Error("book_store_not_v2"));
            }
            tx.execute_batch(SCHEMA)?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            create(&tx, book_id, sleeve_capitals, initial_session, now_ms)?;
        }
        SCHEMA_VERSION => {
            let stored: String =
                tx.query_row("SELECT book_id FROM book WHERE id = 1", [], |row| {
                    row.get(0)
                })?;
            if stored != book_id {
                return Err(Error("book_id_mismatch"));
            }
            if capitals(&tx)? != *sleeve_capitals {
                return Err(Error("sleeve_capital_mismatch"));
            }
            ensure_fills_strategy_exit_constraint(&tx)?;
        }
        _ => return Err(Error("book_store_schema_unknown")),
    }
    tx.commit()?;
    Ok(())
}

/// Load the materialized v2 book state from any open connection.
pub fn load_connection(db: &Connection) -> Result<BookState> {
    rows::load(db)
}

/// Read the current options authority from any open connection.
pub fn authority_connection(db: &Connection) -> Result<OptionsAuthority> {
    rows::authority(db)
}

/// Write `authority` inside an active transaction.
pub fn set_authority_tx(tx: &Connection, authority: OptionsAuthority, now_ms: i64) -> Result<()> {
    rows::write_authority(tx, authority, now_ms)
}

/// Close `session` for new fills. Closing twice keeps the first time.
pub fn close_session_tx(db: &Connection, session: NaiveDate, now_ms: i64) -> Result<()> {
    let changed = db.execute(
        "UPDATE sessions SET closed_ms = coalesce(closed_ms, ?2) WHERE session = ?1",
        params![text(session), now_ms],
    )?;
    if changed == 0 {
        return Err(Error("session_unknown"));
    }
    Ok(())
}

/// Intern `costs` in `cost_stacks` and return its SHA-256 hex digest.
pub fn intern_cost_stack_tx(tx: &Connection, costs: &CostStack) -> Result<String> {
    let body = serde_json::to_string(costs).map_err(|_| Error("cost_stack_invalid"))?;
    let digest = sha256_hex(body.as_bytes());
    tx.execute(
        "INSERT OR IGNORE INTO cost_stacks (sha256, body) VALUES (?1, ?2)",
        params![digest, body],
    )?;
    Ok(digest)
}

/// Load one interned `CostStack` by its SHA-256 hex digest.
pub fn read_cost_stack(db: &Connection, sha256: &str) -> Result<CostStack> {
    let body: String = db
        .query_row(
            "SELECT body FROM cost_stacks WHERE sha256 = ?1",
            [sha256],
            |row| row.get(0),
        )
        .optional()?
        .ok_or(Error("reconcile_cost_stack_missing"))?;
    if sha256_hex(body.as_bytes()) != sha256 {
        return Err(Error("reconcile_cost_stack_digest"));
    }
    serde_json::from_str(&body).map_err(|_| Error("book_store_row_invalid"))
}

/// Append one fill and update its sleeve's materialized lot and cash inside an
/// active transaction.
pub fn record_fill_tx(tx: &Transaction<'_>, fill: &Fill, costs: &CostStack) -> Result<FillOutcome> {
    let body = serde_json::to_string(costs).map_err(|_| Error("cost_stack_invalid"))?;
    let digest = sha256_hex(body.as_bytes());
    if let Some((stored, fee_paise, stored_digest, seq)) = rows::fill_by_order(tx, &fill.order_id)?
    {
        if stored != *fill || stored_digest != digest {
            return Err(Error("order_id_conflict"));
        }
        return Ok(FillOutcome {
            seq,
            fee_paise,
            duplicate: true,
        });
    }
    ensure_open(tx, fill.session)?;
    let mut book = rows::load(tx)?;
    let applied = book.apply_fill(fill, costs)?;
    tx.execute(
        "INSERT OR IGNORE INTO cost_stacks (sha256, body) VALUES (?1, ?2)",
        params![digest, body],
    )?;
    let seq = next_seq(tx)?;
    let (side, availability, reason) = match fill.side {
        FillSide::Buy => ("buy", nivra_core::book::Availability::Settled, None),
        FillSide::Sell { proceeds, reason } => ("sell", proceeds, Some(reason.as_str())),
    };
    tx.execute(
        "INSERT INTO fills (seq, order_id, session, sleeve, product, symbol, class, side,
             units, price_paise, fee_paise, cost_stack, availability, settles_on,
             exit_reason, at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        params![
            seq,
            fill.order_id,
            text(fill.session),
            fill.sleeve.as_str(),
            fill.product.as_str(),
            fill.symbol,
            rows::class_name(fill.class),
            side,
            signed(fill.units)?,
            fill.price_paise,
            applied.fee_paise,
            digest,
            availability.as_str(),
            availability.settles_on().map(text),
            reason,
            fill.at_ms,
        ],
    )?;
    rows::insert_cash(tx, seq, fill.at_ms, &applied.cash)?;
    let sleeve = book.sleeve(fill.sleeve);
    rows::write_positions(tx, fill.sleeve, Some(&fill.symbol), sleeve)?;
    rows::write_cash(tx, fill.sleeve, &sleeve.cash)?;
    Ok(FillOutcome {
        seq,
        fee_paise: applied.fee_paise,
        duplicate: false,
    })
}

/// Append one position event and update its sleeve's materialized lots and cash
/// inside an active transaction.
pub fn record_position_event_tx(
    tx: &Transaction<'_>,
    record: &EventRecord,
) -> Result<EventOutcome> {
    if let Some((stored, seq)) = rows::event_by_id(tx, &record.event_id)? {
        if stored != *record {
            return Err(Error("event_id_conflict"));
        }
        return Ok(EventOutcome {
            seq,
            duplicate: true,
        });
    }
    ensure_open(tx, record.session)?;
    let mut book = rows::load(tx)?;
    let seq = apply_event(tx, &mut book, record)?;
    Ok(EventOutcome {
        seq,
        duplicate: false,
    })
}

/// Replace all `daily_loss` and `drawdown` rows in `risk_latch` with `latches`
/// inside an active transaction, preserving `operator` and `stuck_position`
/// latches set by other paths.
pub fn sync_risk_latches_tx(tx: &Connection, latches: &[RiskLatch]) -> Result<()> {
    for latch in latches {
        latch.validate()?;
    }
    tx.execute(
        "DELETE FROM risk_latch WHERE kind IN ('daily_loss', 'drawdown')",
        [],
    )?;
    for latch in latches {
        rows::write_latch(tx, latch)?;
    }
    Ok(())
}

/// Advance the options authority to `minute` and latch the options sleeve on
/// stuck transition inside an active transaction.
pub fn advance_options_tx(
    tx: &Transaction<'_>,
    schedule: &SlotSchedule,
    minute: u32,
    now_ms: i64,
) -> Result<AuthorityChange> {
    let mut book = rows::load(tx)?;
    let change = book.advance_options(schedule, minute, now_ms)?;
    if change.after != change.before {
        rows::write_authority(tx, change.after, now_ms)?;
    }
    if change.became_stuck() {
        for latch in book.risk().latches().filter(|latch| {
            latch.scope == RiskScope::Sleeve(SleeveId::Options)
                && latch.kind == LatchKind::StuckPosition
        }) {
            rows::write_latch(tx, latch)?;
        }
    }
    Ok(change)
}

/// Record marks on open lots inside an active transaction; a mark for a closed
/// lot is skipped.
pub fn checkpoint_marks_tx(tx: &Connection, marks: &[MarkUpdate]) -> Result<usize> {
    let mut marked = 0;
    let mut update = tx.prepare(
        "UPDATE positions SET mark_paise = ?4, mark_ms = ?5
         WHERE sleeve = ?1 AND product = ?2 AND symbol = ?3",
    )?;
    for mark in marks {
        marked += update.execute(params![
            mark.sleeve.as_str(),
            mark.product.as_str(),
            mark.symbol,
            mark.mark.paise,
            mark.mark.ms,
        ])?;
    }
    Ok(marked)
}

/// Add latency counts per log2 µs bucket for one stage inside an active
/// transaction. Callers keep it out of every ledger transaction.
pub fn record_latency_tx(tx: &Connection, stage: &str, counts: &BTreeMap<u8, u64>) -> Result<()> {
    let mut upsert = tx.prepare(
        "INSERT INTO latency (stage, bucket, count) VALUES (?1, ?2, ?3)
         ON CONFLICT (stage, bucket) DO UPDATE SET count = count + ?3",
    )?;
    for (bucket, count) in counts {
        upsert.execute(params![stage, bucket, signed(*count)?])?;
    }
    Ok(())
}

/// The recorded latency counts per bucket for one stage.
pub fn latency_connection(db: &Connection, stage: &str) -> Result<BTreeMap<u8, u64>> {
    let mut statement = db.prepare("SELECT bucket, count FROM latency WHERE stage = ?1")?;
    let counts = statement
        .query_map([stage], |row| {
            Ok((row.get::<_, u8>(0)?, row.get::<_, i64>(1)?))
        })?
        .map(|row| {
            let (bucket, count) = row?;
            Ok((
                bucket,
                u64::try_from(count).map_err(|_| Error("book_store_row_invalid"))?,
            ))
        })
        .collect::<Result<_>>()?;
    Ok(counts)
}

/// Replay every log from opening capital on `db` and prove the cash ledger,
/// sleeve cash and materialized lots match to the paisa and unit. Works on
/// read-only and immutable connections.
pub fn reconcile_connection(db: &Connection) -> Result<()> {
    let opening = Opening {
        session: day(
            &db.query_row("SELECT min(session) FROM sessions", [], |row| {
                row.get::<_, String>(0)
            })?,
        )?,
        capitals: capitals(db)?,
    };
    let mut log: Vec<(i64, LogEntry)> = Vec::new();
    let sql = format!("SELECT {} FROM fills", rows::FILL_COLUMNS);
    let mut statement = db.prepare(&sql)?;
    let mut cursor = statement.query([])?;
    while let Some(row) = cursor.next()? {
        let (fill, fee_paise, cost_stack, seq) = rows::fill(row)?;
        log.push((
            seq,
            LogEntry::Fill {
                fill,
                fee_paise,
                cost_stack,
            },
        ));
    }
    let sql = format!("SELECT {} FROM position_events", rows::EVENT_COLUMNS);
    let mut statement = db.prepare(&sql)?;
    let mut cursor = statement.query([])?;
    while let Some(row) = cursor.next()? {
        let (record, seq) = rows::event(row)?;
        log.push((seq, LogEntry::Event(record)));
    }
    let mut statement = db.prepare("SELECT seq, to_session FROM rollovers")?;
    let mut cursor = statement.query([])?;
    while let Some(row) = cursor.next()? {
        let to_session = day(&row.get::<_, String>(1)?)?;
        log.push((row.get(0)?, LogEntry::Roll { to_session }));
    }
    log.sort_by_key(|(seq, _)| *seq);
    let next_seq: i64 = db.query_row("SELECT next_seq FROM book", [], |row| row.get(0))?;
    if log.last().is_some_and(|(seq, _)| *seq >= next_seq)
        || log.windows(2).any(|pair| pair[0].0 == pair[1].0)
    {
        return Err(Error("reconcile_sequence_invalid"));
    }
    let mut costs = BTreeMap::new();
    let mut statement = db.prepare("SELECT sha256, body FROM cost_stacks")?;
    let mut cursor = statement.query([])?;
    while let Some(row) = cursor.next()? {
        let digest: String = row.get(0)?;
        let body: String = row.get(1)?;
        if sha256_hex(body.as_bytes()) != digest {
            return Err(Error("reconcile_cost_stack_digest"));
        }
        let stack: CostStack =
            serde_json::from_str(&body).map_err(|_| Error("book_store_row_invalid"))?;
        costs.insert(digest, stack);
    }
    let log: Vec<LogEntry> = log.into_iter().map(|(_, entry)| entry).collect();
    reconcile_from_logs(&opening, &log, &costs, &rows::ledger(db)?, &rows::load(db)?)?;
    Ok(())
}

/// Idempotent session rollover inside an active transaction.
pub fn rollover_tx(
    tx: &Transaction<'_>,
    from_session: NaiveDate,
    to_session: NaiveDate,
    corporate_actions: &[CorporateAction],
    now_ms: i64,
) -> Result<RolloverOutcome> {
    let done: Option<(String, i64, i64, i64)> = tx
        .query_row(
            "SELECT to_session, seq, settled_paise, events FROM rollovers
             WHERE from_session = ?1",
            [text(from_session)],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    if let Some((stored_to, seq, settled_paise, events)) = done {
        if day(&stored_to)? != to_session {
            return Err(Error("rollover_target_mismatch"));
        }
        return Ok(RolloverOutcome {
            seq,
            settled_paise,
            events,
            replayed: true,
        });
    }
    let mut book = rows::load(tx)?;
    if book.session() != from_session {
        return Err(Error("rollover_from_not_current"));
    }
    let closed: Option<i64> = tx.query_row(
        "SELECT closed_ms FROM sessions WHERE session = ?1",
        [text(from_session)],
        |row| row.get(0),
    )?;
    book.rollover_ready()?;
    if closed.is_none() {
        return Err(Error("rollover_session_open"));
    }
    let seq = next_seq(tx)?;
    let settled = book.start_session(to_session)?;
    let settled_paise: i64 = settled
        .iter()
        .filter(|entry| entry.availability == nivra_core::book::Availability::Settled)
        .map(|entry| entry.delta_paise)
        .sum();
    rows::insert_cash(tx, seq, now_ms, &settled)?;
    tx.execute(
        "INSERT INTO sessions (session, opened_ms) VALUES (?1, ?2)",
        params![text(to_session), now_ms],
    )?;
    let mut events = 0;
    for action in corporate_actions {
        for record in book.corporate_records(action, now_ms)? {
            apply_event(tx, &mut book, &record)?;
            events += 1;
        }
    }
    for (id, sleeve) in book.sleeves() {
        rows::write_positions(tx, id, None, sleeve)?;
        rows::write_cash(tx, id, &sleeve.cash)?;
    }
    rows::write_authority(tx, book.authority(), now_ms)?;
    tx.execute(
        "INSERT INTO rollovers (from_session, to_session, seq, settled_paise, events, at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            text(from_session),
            text(to_session),
            seq,
            settled_paise,
            events,
            now_ms
        ],
    )?;
    Ok(RolloverOutcome {
        seq,
        settled_paise,
        events,
        replayed: false,
    })
}

fn create(
    tx: &Transaction<'_>,
    book_id: &str,
    sleeve_capitals: &BTreeMap<SleeveId, i64>,
    session: NaiveDate,
    now_ms: i64,
) -> Result<()> {
    let (book, capital) = BookState::open(session, sleeve_capitals)?;
    tx.execute(
        "INSERT INTO book (id, book_id, created_ms, next_seq) VALUES (1, ?1, ?2, 1)",
        params![book_id, now_ms],
    )?;
    for (sleeve, paise) in sleeve_capitals {
        tx.execute(
            "INSERT INTO sleeve_config (sleeve, capital_paise) VALUES (?1, ?2)",
            params![sleeve.as_str(), paise],
        )?;
    }
    tx.execute(
        "INSERT INTO sessions (session, opened_ms) VALUES (?1, ?2)",
        params![text(session), now_ms],
    )?;
    rows::insert_cash(tx, 0, now_ms, &capital)?;
    for (id, sleeve) in book.sleeves() {
        rows::write_cash(tx, id, &sleeve.cash)?;
    }
    rows::write_authority(tx, book.authority(), now_ms)
}

fn capitals(db: &Connection) -> Result<BTreeMap<SleeveId, i64>> {
    let mut statement = db.prepare("SELECT sleeve, capital_paise FROM sleeve_config")?;
    let mut rows = statement.query([])?;
    let mut capitals = BTreeMap::new();
    while let Some(row) = rows.next()? {
        capitals.insert(parse(&row.get::<_, String>(0)?)?, row.get(1)?);
    }
    Ok(capitals)
}

fn next_seq(db: &Connection) -> Result<i64> {
    Ok(db.query_row(
        "UPDATE book SET next_seq = next_seq + 1 WHERE id = 1 RETURNING next_seq - 1",
        [],
        |row| row.get(0),
    )?)
}

fn ensure_open(db: &Connection, session: NaiveDate) -> Result<()> {
    let closed: Option<Option<i64>> = db
        .query_row(
            "SELECT closed_ms FROM sessions WHERE session = ?1",
            [text(session)],
            |row| row.get(0),
        )
        .optional()?;
    match closed {
        None => Err(Error("session_unknown")),
        Some(Some(_)) => Err(Error("session_closed")),
        Some(None) => Ok(()),
    }
}

/// Apply one event to `book` and write its log rows and touched views.
fn apply_event(db: &Connection, book: &mut BookState, record: &EventRecord) -> Result<i64> {
    let cash = book.apply_position_event(record)?;
    let seq = next_seq(db)?;
    rows::insert_event(db, seq, record)?;
    rows::insert_cash(db, seq, record.at_ms, &cash)?;
    let sleeve = book.sleeve(record.sleeve);
    rows::write_positions(db, record.sleeve, Some(record.event.symbol()), sleeve)?;
    rows::write_cash(db, record.sleeve, &sleeve.cash)?;
    Ok(seq)
}
