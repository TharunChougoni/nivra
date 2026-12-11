//! Per-stage controller latency: log2 µs histograms kept in memory and added
//! to the book's `latency` table once a minute, outside every ledger write.
use nivra_core::latency::Histogram;
use rusqlite::Connection;
use std::collections::BTreeMap;
use std::time::Duration;

/// Least time between two latency writes to the book.
const FLUSH_MS: i64 = 60_000;

/// A timed controller stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::runtime) enum Stage {
    FastTrade,
    TradeSession,
    /// The universe rank on its worker.
    Rank,
    Prepare,
    HistoryAndReadiness,
    Agent,
    PersistBook,
    Publish,
}

impl Stage {
    pub(in crate::runtime) const ALL: [Self; 8] = [
        Self::FastTrade,
        Self::TradeSession,
        Self::Rank,
        Self::Prepare,
        Self::HistoryAndReadiness,
        Self::Agent,
        Self::PersistBook,
        Self::Publish,
    ];

    pub(in crate::runtime) fn as_str(self) -> &'static str {
        match self {
            Self::FastTrade => "fast_trade",
            Self::TradeSession => "trade_session",
            Self::Rank => "rank",
            Self::Prepare => "prepare",
            Self::HistoryAndReadiness => "history_and_readiness",
            Self::Agent => "agent",
            Self::PersistBook => "persist_book",
            Self::Publish => "publish",
        }
    }
}

/// The book's stage histograms. `total` is every sample the open book holds,
/// written or not; `pending` is what the next flush adds.
pub(in crate::runtime) struct ControllerLatency {
    total: [Histogram; Stage::ALL.len()],
    pending: [Histogram; Stage::ALL.len()],
    last_flush: i64,
}

impl ControllerLatency {
    /// Resume the totals the book already holds.
    pub(in crate::runtime) fn load(db: &Connection, now: i64) -> crate::runtime::Result<Self> {
        let mut total = [Histogram::default(); Stage::ALL.len()];
        for (slot, stage) in total.iter_mut().zip(Stage::ALL) {
            let counts = nivra_store::book_store::latency_connection(db, stage.as_str())
                .map_err(|e| crate::runtime::Fail::new(e.0))?;
            *slot = Histogram::from_buckets(counts);
        }
        Ok(Self {
            total,
            pending: [Histogram::default(); Stage::ALL.len()],
            last_flush: now,
        })
    }

    /// Count one sample. Array writes only: this runs on the hot path.
    pub(in crate::runtime) fn record(&mut self, stage: Stage, elapsed: Duration) {
        let micros = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        self.total[stage as usize].record(micros);
        self.pending[stage as usize].record(micros);
    }

    /// Flush once [`FLUSH_MS`] has passed since the last flush.
    pub(in crate::runtime) fn flush_due(
        &mut self,
        db: &mut Connection,
        now: i64,
    ) -> crate::runtime::Result<()> {
        if now.saturating_sub(self.last_flush) < FLUSH_MS {
            return Ok(());
        }
        self.flush(db, now)
    }

    /// Add the pending counts to the book in one transaction of their own.
    /// A failed write keeps them pending for the next flush.
    pub(in crate::runtime) fn flush(
        &mut self,
        db: &mut Connection,
        now: i64,
    ) -> crate::runtime::Result<()> {
        self.last_flush = now;
        if self.pending.iter().all(Histogram::is_empty) {
            return Ok(());
        }
        let tx = db.transaction()?;
        for (stage, pending) in Stage::ALL.iter().zip(&self.pending) {
            let counts = pending.buckets().collect::<BTreeMap<_, _>>();
            if !counts.is_empty() {
                nivra_store::book_store::record_latency_tx(&tx, stage.as_str(), &counts)
                    .map_err(|e| crate::runtime::Fail::new(e.0))?;
            }
        }
        tx.commit()?;
        self.pending = [Histogram::default(); Stage::ALL.len()];
        Ok(())
    }

    /// Every sample the open book holds, copied for the dashboard view.
    pub(in crate::runtime) fn totals(&self) -> LatencyTotals {
        LatencyTotals(self.total)
    }
}

/// A copy of the stage totals, read off the controller thread.
#[derive(Clone, Copy)]
pub(in crate::runtime) struct LatencyTotals([Histogram; Stage::ALL.len()]);

impl LatencyTotals {
    /// The dashboard readout: per-stage percentiles and the book's size.
    pub(in crate::runtime) fn view(&self, db_size_bytes: Option<u64>) -> serde_json::Value {
        let stages = Stage::ALL
            .iter()
            .zip(&self.0)
            .map(|(stage, histogram)| {
                (
                    stage.as_str().to_owned(),
                    serde_json::json!(histogram.summary()),
                )
            })
            .collect::<serde_json::Map<_, _>>();
        serde_json::json!({
            "unit": "log2_us_bucket_upper_bound",
            "stages": stages,
            "db_size_bytes": db_size_bytes,
        })
    }
}
