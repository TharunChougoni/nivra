//! Bounded account-equity observations for the authenticated workspace.
//! Display evidence only; original portfolio checkpoints remain authoritative.
use nivra_core::{book::SleeveId, finance::Amount};
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};

#[derive(serde::Serialize, serde::Deserialize)]
pub struct SleeveCheckpoint {
    pub equity: Amount,
    pub stale_marks: usize,
}

/// One recorded equity checkpoint. Cash and equity are exact decimal strings;
/// `stale_marks` counts held marks that were already older than the executable
/// bound. Old rows without freshness metadata carry no count.
#[derive(Clone, Copy)]
pub struct EquityCheckpoint<'a> {
    pub at: i64,
    pub cash: &'a str,
    pub equity: &'a str,
    pub stale_marks: Option<usize>,
    pub sleeves: Option<&'a BTreeMap<SleeveId, SleeveCheckpoint>>,
}

pub struct EquitySeries {
    points: VecDeque<Value>,
    last_at: i64,
    interval_ms: i64,
    max_points: usize,
}

impl EquitySeries {
    pub fn new(interval_ms: u64, max_points: usize) -> Self {
        Self {
            points: VecDeque::new(),
            last_at: 0,
            interval_ms: interval_ms.min(i64::MAX as u64) as i64,
            max_points: max_points.max(1),
        }
    }

    pub fn reset(&mut self) {
        self.points.clear();
        self.last_at = 0;
    }

    /// Let the publisher skip valuing sleeves between sample times.
    pub fn accepts(&self, at: i64) -> bool {
        at > 0
            && (self.last_at == 0
                || at == self.last_at
                || at.saturating_sub(self.last_at) >= self.interval_ms)
    }

    /// Append one recorded checkpoint. A repeated checkpoint replaces only the
    /// tail; an older one is ignored and never rewrites earlier observations.
    /// True when the tail changed, so the caller can record the same checkpoint
    /// in the book.
    pub fn observe(&mut self, checkpoint: EquityCheckpoint<'_>) -> bool {
        let EquityCheckpoint {
            at,
            cash,
            equity,
            stale_marks,
            sleeves,
        } = checkpoint;
        if !self.accepts(at) || cash.is_empty() || equity.is_empty() {
            return false;
        }
        let point = json!({
            "at": at,
            "cash": cash,
            "sleeves": sleeves,
            "equity": equity,
            "marks_stale": stale_marks.map(|count| count > 0),
            "stale_mark_count": stale_marks,
            "mark_basis": "recorded_position_marks",
            "execution_authority": false,
        });
        if at == self.last_at
            && let Some(last) = self.points.back_mut()
        {
            *last = point;
            return true;
        }
        self.last_at = at;
        self.points.push_back(point);
        while self.points.len() > self.max_points {
            self.points.pop_front();
        }
        true
    }

    pub fn points(&self, from: Option<i64>, to: Option<i64>, limit: usize) -> Vec<Value> {
        let mut rows = self
            .points
            .iter()
            .filter(|point| {
                let at = point["at"].as_i64().unwrap_or(0);
                from.is_none_or(|from| at >= from) && to.is_none_or(|to| at <= to)
            })
            .cloned()
            .collect::<Vec<_>>();
        if rows.len() > limit {
            rows = rows.split_off(rows.len() - limit);
        }
        rows
    }

    pub fn last_at(&self) -> Option<i64> {
        self.points.back().and_then(|point| point["at"].as_i64())
    }
}
