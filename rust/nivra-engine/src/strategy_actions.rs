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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    /// A full-universe session holds far more than 10,000 receipts and 100,000
    /// quotes. The replay reads such a tape instead of refusing it.
    #[test]
    fn a_tape_past_ten_thousand_receipts_and_100k_quotes_parses() {
        let at = chrono::DateTime::parse_from_rfc3339("2026-10-16T09:15:00+05:30")
            .unwrap()
            .timestamp_millis();
        let instruments: BTreeMap<String, Instrument> = (0..20)
            .map(|i| {
                let key = format!("SYNTHETIC|{i}");
                let instrument =
                    json!({"key":key,"symbol":format!("S{i}"),"series":"EQ","tick":"0.05"});
                (key, serde_json::from_value(instrument).unwrap())
            })
            .collect();
        let events: String = (0..10_001i64)
            .map(|n| {
                let now = at + n;
                let observations: Vec<Value> = instruments
                    .keys()
                    .map(|key| json!({"key":key,"quote":{"bid":"99","ask":"100","bid_units":10,"ask_units":10,"source":now,"receipt":now},"lower_circuit_limit":"50","upper_circuit_limit":"200","volume":1}))
                    .collect();
                format!("{}\n", json!({"at":now,"available_at":now,"kind":"screen","observations":observations}))
            })
            .collect();
        let day = "2026-10-16".parse().unwrap();
        let mut check = EventCheck::new(day, day, &instruments);
        let tape = events
            .lines()
            .map(|line| {
                let event = parse_event_line(line.as_bytes()).unwrap();
                check.event(&event).unwrap();
                event
            })
            .collect::<Vec<_>>();
        assert_eq!(tape.len(), 10_001);
        assert_eq!(
            tape.iter().map(|e| e.observations.len()).sum::<usize>(),
            200_020
        );
    }
}
