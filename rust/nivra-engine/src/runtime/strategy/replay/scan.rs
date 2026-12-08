//! The scanner side of a replay. A strategy's actions change the book and
//! depth, never the scanner, so the replay can scan the next event while the
//! strategy works on the current one.
use super::local;
use crate::runtime::Result;
use crate::runtime::strategy::Prospect;
use crate::runtime::strategy::selection::REFRESH_MS;
use chrono::NaiveDate;
use nivra_core::{
    execution::{Instrument, Sample, Scanner},
    historical::{Event, EventKind},
    market::MAX_FINANCIAL_AGE_MS,
};
use std::collections::BTreeMap;

/// Universe ranks the ranker hands the selection on each refresh.
pub(super) const RANKED: usize = 40;

pub(super) struct Scan<'a> {
    pub scanner: Scanner,
    universe: &'a BTreeMap<String, Instrument>,
    session: Option<NaiveDate>,
    next_refresh: i64,
}

/// One event after the scanner has seen it.
pub(super) struct Scanned {
    pub event: Event,
    pub day: NaiveDate,
    /// The event opens a session: the replay clears its selection and depth.
    pub new_session: bool,
    /// The universe ranking, when a selection refresh is due at this event.
    pub ranked: Option<Vec<Prospect>>,
}

impl<'a> Scan<'a> {
    pub(super) fn new(scanner: Scanner, universe: &'a BTreeMap<String, Instrument>) -> Self {
        Self {
            scanner,
            universe,
            session: None,
            next_refresh: 0,
        }
    }

    /// Scan the tape's next event.
    pub(super) fn next(
        &mut self,
        tape: &mut impl Iterator<Item = Result<Event>>,
    ) -> Option<Result<Scanned>> {
        tape.next()
            .map(|event| event.and_then(|event| self.event(event)))
    }

    /// Feed every newer receipt to the scanner, starting each session from
    /// prepared volumes only, and rank the universe when a refresh is due.
    pub(super) fn event(&mut self, event: Event) -> Result<Scanned> {
        let now = event.at;
        let day = local(now)?.date_naive();
        let new_session = self.session != Some(day);
        if new_session {
            self.session = Some(day);
            self.next_refresh = now;
            for sample in self.scanner.samples.values_mut() {
                *sample = Sample {
                    avg_daily_volume: sample.avg_daily_volume,
                    avg_daily_volume_sessions: sample.avg_daily_volume_sessions,
                    ..Default::default()
                };
            }
        }
        let screening = matches!(event.kind, EventKind::Screen);
        for o in &event.observations {
            if self.scanner.samples.get(&o.key).is_none_or(|previous| {
                o.quote.receipt > previous.seen
                    && previous
                        .source
                        .is_none_or(|source| o.quote.source >= source)
            }) {
                if !screening || o.archive_sha256.is_some() {
                    self.scanner.observe_fields(
                        now,
                        &self.universe[&o.key],
                        &o.quote,
                        &o.fields(),
                    )?;
                } else {
                    self.scanner.observe_price(
                        now,
                        &o.key,
                        o.quote.bid,
                        o.quote.source,
                        o.quote.receipt,
                        MAX_FINANCIAL_AGE_MS,
                        Some(&o.fields()),
                    )?;
                }
            }
        }
        let ranked = if now >= self.next_refresh {
            let ranked = super::super::prospects(&self.scanner, now, RANKED)?;
            self.next_refresh = now.saturating_add(REFRESH_MS);
            Some(ranked)
        } else {
            None
        };
        Ok(Scanned {
            event,
            day,
            new_session,
            ranked,
        })
    }
}
