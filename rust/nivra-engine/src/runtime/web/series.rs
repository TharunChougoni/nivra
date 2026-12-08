//! Bounded account-equity observations for the authenticated workspace.
//! Display evidence only; original portfolio checkpoints remain authoritative.
use serde_json::{Value, json};
use std::collections::VecDeque;

/// One recorded equity checkpoint. Cash and equity are exact decimal strings;
/// `stale_marks` counts held marks that were already older than the executable
/// bound. Old rows without freshness metadata carry no count.
#[derive(Clone, Copy)]
pub(crate) struct EquityCheckpoint<'a> {
    pub(crate) at: i64,
    pub(crate) cash: &'a str,
    pub(crate) equity: &'a str,
    pub(crate) stale_marks: Option<usize>,
}

pub(crate) struct EquitySeries {
    points: VecDeque<Value>,
    last_at: i64,
    interval_ms: i64,
    max_points: usize,
}

impl EquitySeries {
    pub(crate) fn new(interval_ms: u64, max_points: usize) -> Self {
        Self {
            points: VecDeque::new(),
            last_at: 0,
            interval_ms: interval_ms.min(i64::MAX as u64) as i64,
            max_points: max_points.max(1),
        }
    }

    pub(crate) fn reset(&mut self) {
        self.points.clear();
        self.last_at = 0;
    }

    /// Append one recorded checkpoint. A repeated checkpoint replaces only the
    /// tail; an older one is ignored and never rewrites earlier observations.
    /// True when the tail changed, so the caller can record the same checkpoint
    /// in the book.
    pub(crate) fn observe(&mut self, checkpoint: EquityCheckpoint<'_>) -> bool {
        let EquityCheckpoint {
            at,
            cash,
            equity,
            stale_marks,
        } = checkpoint;
        if at <= 0 || cash.is_empty() || equity.is_empty() {
            return false;
        }
        let point = json!({
            "at": at,
            "cash": cash,
            "equity": equity,
            "marks_stale": stale_marks.map(|count| count > 0),
            "stale_mark_count": stale_marks,
            "mark_basis": "recorded_position_marks",
            "execution_authority": false,
        });
        if let Some(last) = self.points.back_mut() {
            if at == self.last_at {
                *last = point;
                return true;
            }
            if at < self.last_at {
                return false;
            }
        }
        if self.last_at > 0 && at.saturating_sub(self.last_at) < self.interval_ms {
            return false;
        }
        self.last_at = at;
        self.points.push_back(point);
        while self.points.len() > self.max_points {
            self.points.pop_front();
        }
        true
    }

    pub(crate) fn points(&self, from: Option<i64>, to: Option<i64>, limit: usize) -> Vec<Value> {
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

    pub(crate) fn last_at(&self) -> Option<i64> {
        self.points.back().and_then(|point| point["at"].as_i64())
    }
}
