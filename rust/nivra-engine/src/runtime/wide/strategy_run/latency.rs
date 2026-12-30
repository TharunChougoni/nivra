use super::*;
use std::collections::VecDeque;

pub(super) const CALL_WINDOW: usize = 256;

struct SleeveSql {
    create: &'static str,
    insert: &'static str,
    prune: &'static str,
    select: &'static str,
}

const CASH_SQL: SleeveSql = SleeveSql {
    create: "CREATE TABLE IF NOT EXISTS strategy_call_timing(id INTEGER PRIMARY KEY, body TEXT NOT NULL);",
    insert: "INSERT INTO strategy_call_timing(body) VALUES(?)",
    prune: "DELETE FROM strategy_call_timing WHERE id <= last_insert_rowid() - ?",
    select: "SELECT body FROM strategy_call_timing ORDER BY id DESC LIMIT ?",
};

const OPTIONS_SQL: SleeveSql = SleeveSql {
    create: "CREATE TABLE IF NOT EXISTS option_strategy_call_timing(id INTEGER PRIMARY KEY, body TEXT NOT NULL);",
    insert: "INSERT INTO option_strategy_call_timing(body) VALUES(?)",
    prune: "DELETE FROM option_strategy_call_timing WHERE id <= last_insert_rowid() - ?",
    select: "SELECT body FROM option_strategy_call_timing ORDER BY id DESC LIMIT ?",
};

const COUNTS_CREATE: &str = "CREATE TABLE IF NOT EXISTS strategy_call_counts(strategy_id TEXT PRIMARY KEY, calls INTEGER NOT NULL, first_at INTEGER NOT NULL, last_at INTEGER NOT NULL);";
const COUNTS_UPSERT: &str = "INSERT INTO strategy_call_counts(strategy_id, calls, first_at, last_at) VALUES(?1, ?2, ?3, ?4) ON CONFLICT(strategy_id) DO UPDATE SET calls = calls + excluded.calls, first_at = min(first_at, excluded.first_at), last_at = max(last_at, excluded.last_at)";

/// Each sleeve keeps its own window, so a busy one never evicts the other's.
fn sql(sleeve: SleeveId) -> &'static SleeveSql {
    match sleeve {
        // The swing sleeve runs no strategy yet; its calls would be cash.
        SleeveId::CashIntraday | SleeveId::CashSwing => &CASH_SQL,
        SleeveId::Options => &OPTIONS_SQL,
    }
}

fn is_missing_table(error: &rusqlite::Error) -> bool {
    matches!(error, rusqlite::Error::SqliteFailure(_, Some(msg)) if msg.contains("no such table"))
}

#[derive(Clone, Copy, Deserialize, Serialize)]
pub(super) struct QuoteTime {
    source_at_ms: i64,
    received_at_ms: i64,
}

impl From<&Quote> for QuoteTime {
    fn from(quote: &Quote) -> Self {
        Self {
            source_at_ms: quote.source,
            received_at_ms: quote.receipt,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct GateTime {
    pub index: usize,
    pub quote: QuoteTime,
    pub decided_at_ms: i64,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Timing {
    strategy_id: String,
    #[serde(default)]
    pub writer_generation: Option<i64>,
    observed_at_ms: i64,
    /// Newest executable receipt in the observation. Each gate sample below
    /// carries the exact quote for its action.
    quote: Option<QuoteTime>,
    #[serde(default)]
    pub switch_requested_at_ms: Option<i64>,
    pub submitted_at_ms: Option<i64>,
    pub reply_received_at_ms: Option<i64>,
    pub book_locked_at_ms: Option<i64>,
    pub gates: Vec<GateTime>,
    pub outcome: String,
}

impl Timing {
    pub(super) fn new(
        strategy_id: String,
        observed_at_ms: i64,
        quotes: &BTreeMap<String, Quote>,
    ) -> Self {
        Self {
            strategy_id,
            writer_generation: None,
            observed_at_ms,
            quote: quotes
                .values()
                .max_by_key(|q| (q.receipt, q.source))
                .map(QuoteTime::from),
            switch_requested_at_ms: None,
            submitted_at_ms: None,
            reply_received_at_ms: None,
            book_locked_at_ms: None,
            gates: Vec::new(),
            outcome: String::new(),
        }
    }
}

/// Write a batch of timing records on an existing connection or transaction and
/// prune once to `CALL_WINDOW`. When the connection is in autocommit mode, wraps
/// the batch in one `IMMEDIATE` transaction so all rows commit in a single sync.
pub(super) fn record_batch(
    db: &Connection,
    sleeve: SleeveId,
    pending: &VecDeque<Timing>,
    current: Option<&Timing>,
) -> Result<()> {
    if pending.is_empty() && current.is_none() {
        return Ok(());
    }
    let own_tx = db.is_autocommit();
    if own_tx {
        db.execute_batch("BEGIN IMMEDIATE")?;
    }
    let write = (|| -> Result<()> {
        let s = sql(sleeve);
        let mut insert = match db.prepare(s.insert) {
            Ok(stmt) => stmt,
            Err(ref error) if is_missing_table(error) => {
                db.execute_batch(s.create)?;
                db.prepare(s.insert)?
            }
            Err(error) => return Err(error.into()),
        };
        let mut by_strategy: BTreeMap<&str, (i64, i64, i64)> = BTreeMap::new();
        for timing in pending.iter().chain(current) {
            insert.execute([serde_json::to_string(timing)?])?;
            let entry = by_strategy.entry(timing.strategy_id.as_str()).or_insert((
                0,
                timing.observed_at_ms,
                timing.observed_at_ms,
            ));
            entry.0 += 1;
            entry.1 = entry.1.min(timing.observed_at_ms);
            entry.2 = entry.2.max(timing.observed_at_ms);
        }
        db.execute(s.prune, [CALL_WINDOW as i64])?;
        if !by_strategy.is_empty() {
            let mut upsert = match db.prepare(COUNTS_UPSERT) {
                Ok(stmt) => stmt,
                Err(ref error) if is_missing_table(error) => {
                    db.execute_batch(COUNTS_CREATE)?;
                    db.prepare(COUNTS_UPSERT)?
                }
                Err(error) => return Err(error.into()),
            };
            for (strategy_id, (calls, first_at, last_at)) in by_strategy {
                upsert.execute(rusqlite::params![strategy_id, calls, first_at, last_at])?;
            }
        }
        Ok(())
    })();
    if own_tx {
        match write {
            Ok(()) => db.execute_batch("COMMIT")?,
            Err(error) => {
                let _ = db.execute_batch("ROLLBACK");
                return Err(error);
            }
        }
    } else {
        write?;
    }
    Ok(())
}

/// Record a batch in one `IMMEDIATE` transaction and clear `pending` on success.
pub(super) fn flush_in_tx(
    db: &Connection,
    sleeve: SleeveId,
    pending: &mut VecDeque<Timing>,
    current: Option<&Timing>,
) -> Result<()> {
    record_batch(db, sleeve, pending, current)?;
    pending.clear();
    Ok(())
}

fn accumulate(call: &Timing, hops: &mut [(&str, Vec<i64>); 9]) {
    let mut add = |hop: usize, start: Option<i64>, end: Option<i64>| {
        if let Some(ms) = start
            .zip(end)
            .and_then(|(a, b)| b.checked_sub(a))
            .filter(|&ms| ms >= 0)
        {
            hops[hop].1.push(ms);
        }
    };
    if let Some(quote) = call.quote {
        add(0, Some(quote.source_at_ms), Some(quote.received_at_ms));
        add(1, Some(quote.received_at_ms), Some(call.observed_at_ms));
    }
    add(2, Some(call.observed_at_ms), call.submitted_at_ms);
    add(3, call.submitted_at_ms, call.reply_received_at_ms);
    add(4, call.reply_received_at_ms, call.book_locked_at_ms);
    add(8, call.switch_requested_at_ms, call.submitted_at_ms);
    for gate in &call.gates {
        add(5, call.book_locked_at_ms, Some(gate.decided_at_ms));
        add(6, call.reply_received_at_ms, Some(gate.decided_at_ms));
        add(7, Some(gate.quote.source_at_ms), Some(gate.decided_at_ms));
    }
}

pub(super) fn summary(
    db: &Connection,
    sleeve: SleeveId,
    pending: &VecDeque<Timing>,
) -> Result<Value> {
    let s = sql(sleeve);
    let mut hops: [(&str, Vec<i64>); 9] = [
        ("quote_source_to_receipt", Vec::new()),
        ("receipt_to_observation", Vec::new()),
        ("observation_to_submit", Vec::new()),
        ("submit_to_reply", Vec::new()),
        ("reply_to_book_lock", Vec::new()),
        ("book_lock_to_gate", Vec::new()),
        ("reply_to_gate", Vec::new()),
        ("quote_source_to_gate", Vec::new()),
        ("switch_to_first_call", Vec::new()),
    ];
    let mut calls = 0usize;
    let take_pending = pending.len().min(CALL_WINDOW);
    for call in pending.iter().rev().take(take_pending) {
        accumulate(call, &mut hops);
        calls += 1;
    }
    let remaining = CALL_WINDOW.saturating_sub(calls);
    if remaining > 0 {
        match db.prepare(s.select) {
            Ok(mut query) => {
                let rows = query.query_map([remaining as i64], |row| row.get::<_, String>(0))?;
                for row in rows {
                    let call: Timing = serde_json::from_str(&row?)?;
                    accumulate(&call, &mut hops);
                    calls += 1;
                }
            }
            Err(ref error) if is_missing_table(error) => {}
            Err(error) => return Err(error.into()),
        }
    }
    let mut result = json!({"calls": calls, "window_calls": CALL_WINDOW as i64});
    for (name, mut samples) in hops {
        samples.sort_unstable();
        let count = samples.len();
        let percentile = |n: usize| {
            count
                .checked_mul(n)
                .map(|rank| rank.div_ceil(100))
                .and_then(|rank| rank.checked_sub(1))
                .map(|index| samples[index])
        };
        result[name] = json!({
            "samples": count,
            "p50_ms": percentile(50),
            "p95_ms": percentile(95),
            "p99_ms": percentile(99),
        });
    }
    Ok(result)
}
