//! A session's dated instrument master: the tick, lot and suspension status
//! of every key it may trade, with the date the values describe.
//!
//! The values are always read from the instrument master the session
//! prepared, never from a default or an older day's file. A master for another
//! date cannot speak for today: [`SessionMaster::tradeable`] refuses it with an
//! explicit code instead of trading on stale terms.
use crate::finance::Price;
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The tick, lot and suspension status of one key on one session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Terms {
    pub tick: Price,
    pub lot: u64,
    /// The session's master lists the key as suspended: it cannot trade,
    /// size or quote as if live.
    pub suspended: bool,
}

impl Terms {
    pub const fn new(tick: Price, lot: u64, suspended: bool) -> Self {
        Self {
            tick,
            lot,
            suspended,
        }
    }
}

/// A recorded, dated instrument master.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionMaster {
    /// The session whose terms these are.
    session: NaiveDate,
    /// The provider sources the terms were read from.
    source: String,
    /// The digest of those sources, so a changed file is visible.
    sha256: String,
    received_ms: i64,
    terms: BTreeMap<String, Terms>,
}

/// The master is for another session than the one being traded.
pub const SESSION_MISMATCH: &str = "instrument_authority_session_mismatch";
/// The key has no terms in this session's master.
pub const MISSING: &str = "instrument_authority_missing";
/// The session's master lists the key as suspended.
pub const SUSPENDED: &str = "instrument_suspended";

impl SessionMaster {
    pub fn new(
        session: NaiveDate,
        source: impl Into<String>,
        sha256: impl Into<String>,
        received_ms: i64,
        terms: BTreeMap<String, Terms>,
    ) -> Self {
        Self {
            session,
            source: source.into(),
            sha256: sha256.into(),
            received_ms,
            terms,
        }
    }

    pub const fn session(&self) -> NaiveDate {
        self.session
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    pub const fn received_ms(&self) -> i64 {
        self.received_ms
    }

    pub fn len(&self) -> usize {
        self.terms.len()
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    pub fn suspended_count(&self) -> usize {
        self.terms.values().filter(|terms| terms.suspended).count()
    }

    /// The suspended keys, in key order, for a bounded health sample.
    pub fn suspended(&self) -> impl Iterator<Item = &str> {
        self.terms
            .iter()
            .filter(|(_, terms)| terms.suspended)
            .map(|(key, _)| key.as_str())
    }

    pub fn terms(&self, key: &str) -> Option<&Terms> {
        self.terms.get(key)
    }

    /// The terms a trade of `key` on `session` may use. The date comes first:
    /// a master for another session is refused even when the key is in it.
    pub fn tradeable(&self, session: NaiveDate, key: &str) -> Result<&Terms, &'static str> {
        if session != self.session {
            return Err(SESSION_MISMATCH);
        }
        let terms = self.terms.get(key).ok_or(MISSING)?;
        if terms.suspended {
            return Err(SUSPENDED);
        }
        Ok(terms)
    }

    pub fn tick(&self, session: NaiveDate, key: &str) -> Result<Price, &'static str> {
        self.tradeable(session, key).map(|terms| terms.tick)
    }

    pub fn lot(&self, session: NaiveDate, key: &str) -> Result<u64, &'static str> {
        self.tradeable(session, key).map(|terms| terms.lot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::finance::Amount;

    fn price(text: &str) -> Price {
        Price::try_from(Amount::parse(text).unwrap()).unwrap()
    }

    fn master(session: &str) -> SessionMaster {
        SessionMaster::new(
            NaiveDate::parse_from_str(session, "%Y-%m-%d").unwrap(),
            "nse_cm_security+upstox_bod",
            "fixture-sha256",
            1_000,
            BTreeMap::from([
                (
                    "NSE_EQ|INE000000001".to_owned(),
                    Terms::new(price("0.05"), 1, false),
                ),
                (
                    "NSE_EQ|INE000000002".to_owned(),
                    Terms::new(price("0.01"), 1, true),
                ),
            ]),
        )
    }

    fn day(text: &str) -> NaiveDate {
        NaiveDate::parse_from_str(text, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn a_master_speaks_only_for_its_own_session() {
        let m = master("2026-10-16");
        assert_eq!(m.session(), day("2026-10-16"));
        assert_eq!(m.len(), 2);
        assert_eq!(
            m.tick(day("2026-10-16"), "NSE_EQ|INE000000001").unwrap(),
            price("0.05")
        );
        assert_eq!(
            m.tradeable(day("2026-10-16"), "NSE_EQ|INE000000001")
                .unwrap()
                .lot,
            1
        );
        // Another day's file is refused before the key is even looked up.
        assert_eq!(
            m.tradeable(day("2026-10-15"), "NSE_EQ|INE000000001"),
            Err(SESSION_MISMATCH)
        );
        assert_eq!(
            m.tick(day("2026-10-17"), "NSE_EQ|UNKNOWN"),
            Err(SESSION_MISMATCH)
        );
        assert_eq!(m.tick(day("2026-10-16"), "NSE_EQ|UNKNOWN"), Err(MISSING));
    }

    #[test]
    fn a_suspended_key_is_recorded_but_never_tradeable() {
        let m = master("2026-10-16");
        assert_eq!(m.suspended_count(), 1);
        assert_eq!(m.suspended().collect::<Vec<_>>(), ["NSE_EQ|INE000000002"]);
        assert_eq!(
            m.terms("NSE_EQ|INE000000002"),
            Some(&Terms::new(price("0.01"), 1, true))
        );
        assert_eq!(
            m.tradeable(day("2026-10-16"), "NSE_EQ|INE000000002"),
            Err(SUSPENDED)
        );
        assert_eq!(
            m.lot(day("2026-10-16"), "NSE_EQ|INE000000002"),
            Err(SUSPENDED)
        );
    }

    #[test]
    fn the_master_round_trips_with_its_date_and_hashes() {
        let m = master("2026-10-16");
        let bytes = serde_json::to_vec(&m).unwrap();
        assert_eq!(serde_json::from_slice::<SessionMaster>(&bytes).unwrap(), m);
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("2026-10-16"));
        assert!(text.contains("fixture-sha256"));
        assert!(text.contains("\"suspended\":true"));
    }
}
