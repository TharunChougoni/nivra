//! Offline action-tape event checks over original quote receipts.
use nivra_core::{execution::Instrument, finance::CashOrderGrid, historical::Event};
use std::collections::{BTreeMap, BTreeSet};

/// Checks typed events one at a time, in order: each event lies inside the
/// tape's dates, after the previous one, and quotes only known instruments
/// with valid prices. Memory does not grow with the tape, so a caller can
/// stream a window of any length.
pub struct EventCheck<'a> {
    first_day: chrono::NaiveDate,
    last_day: chrono::NaiveDate,
    instruments: &'a BTreeMap<String, Instrument>,
    last_at: Option<i64>,
}

impl<'a> EventCheck<'a> {
    pub fn new(
        first_day: chrono::NaiveDate,
        last_day: chrono::NaiveDate,
        instruments: &'a BTreeMap<String, Instrument>,
    ) -> Self {
        Self {
            first_day,
            last_day,
            instruments,
            last_at: None,
        }
    }

    pub fn event(&mut self, event: &Event) -> Result<(), String> {
        let day = nivra_core::time::ist_date_opt(event.at).ok_or("action_replay_clock_invalid")?;
        if day < self.first_day
            || day > self.last_day
            || self.last_at.is_some_and(|previous| previous > event.at)
            || event.available_at > event.at
        {
            return Err("action_replay_chronology_invalid".into());
        }
        let mut seen = BTreeSet::new();
        for o in &event.observations {
            let i = self
                .instruments
                .get(&o.key)
                .ok_or("action_replay_quote_identity")?;
            let q = &o.quote;
            let grid = CashOrderGrid::new(1, i.tick).map_err(|_| "action_replay_quote_invalid")?;
            if !seen.insert(&o.key)
                || q.source > q.receipt
                || q.receipt > event.available_at
                || q.ask < q.bid
                || grid.validate(1, q.bid).is_err()
                || grid.validate(1, q.ask).is_err()
                || !q.valid_deeper_bids(i.tick)
            {
                return Err("action_replay_quote_invalid".into());
            }
        }
        self.last_at = Some(event.at);
        Ok(())
    }
}

pub fn parse_event_line(line: &[u8]) -> Result<Event, String> {
    if line.len() > 2_000_000 {
        return Err("action_replay_input_limit".into());
    }
    serde_json::from_slice(line).map_err(|_| "action_replay_event_invalid".into())
}
