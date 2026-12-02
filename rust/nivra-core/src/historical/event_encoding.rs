use super::{Event, EventKind};

fn text(bytes: &mut Vec<u8>, value: &str) {
    bytes.extend_from_slice(&(value.len() as u64).to_le_bytes());
    bytes.extend_from_slice(value.as_bytes());
}

fn optional<T>(bytes: &mut Vec<u8>, value: Option<T>, put: impl FnOnce(&mut Vec<u8>, T)) {
    bytes.push(u8::from(value.is_some()));
    if let Some(value) = value {
        put(bytes, value);
    }
}

impl Event {
    /// Version 2 of the canonical typed-event encoding. Hash a stream with
    /// the prefix `nivra-replay-events-v2\0` and these self-delimiting records.
    ///
    /// Version 2 carries the session VWAP as the exact canonical decimal every
    /// other price in the record already uses, so a tape recorded at paise
    /// precision hashes its price and its VWAP the same way. Version 1 wrote
    /// that one field as `f64` bits, so the two versions never share a digest.
    pub fn encode(&self, bytes: &mut Vec<u8>) {
        bytes.extend_from_slice(&self.at.to_le_bytes());
        bytes.extend_from_slice(&self.available_at.to_le_bytes());
        bytes.push(match self.kind {
            EventKind::Protection => 0,
            EventKind::Screen => 1,
            EventKind::Entry => 2,
        });
        bytes.extend_from_slice(&(self.observations.len() as u64).to_le_bytes());
        for observation in &self.observations {
            text(bytes, &observation.key);
            let q = &observation.quote;
            for amount in [
                q.bid.amount(),
                q.ask.amount(),
                observation.lower_circuit_limit,
                observation.upper_circuit_limit,
            ] {
                bytes.extend_from_slice(&amount.canonical_bytes());
            }
            for value in [q.source, q.receipt] {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            for value in [q.bid_units, q.ask_units, observation.volume] {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            optional(bytes, observation.session_vwap, |b, v| {
                b.extend_from_slice(&v.amount().canonical_bytes())
            });
            for qty in [
                observation.total_buy_quantity,
                observation.total_sell_quantity,
            ] {
                optional(bytes, qty, |b, v| b.extend_from_slice(&v.to_le_bytes()));
            }
            optional(bytes, observation.archive_sha256.as_deref(), text);
            for clock in [observation.event_at_ms, observation.available_at_ms] {
                optional(bytes, clock, |b, v| b.extend_from_slice(&v.to_le_bytes()));
            }
            optional(bytes, observation.purpose.as_deref(), text);
        }
    }
}
