use super::*;
use nivra_core::time::ExchangeDate;
use nivra_store::market_archive::{quote_receipt_bodies, quote_receipt_ids, quote_watermark};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DailyWindow {
    pub from_minute: u32,
    pub to_minute: u32,
}

impl DailyWindow {
    pub(crate) fn validate(self) -> bool {
        self.from_minute < self.to_minute && self.to_minute <= 1440
    }
}

pub(crate) struct ArchiveWindow {
    pub max_days: i64,
    pub from_session: NaiveDate,
    pub to_session: NaiveDate,
    pub from_ms: i64,
    pub to_ms: i64,
    pub daily: Option<DailyWindow>,
    pub receipt_id: Option<i64>,
}

#[derive(Serialize)]
pub(crate) struct ArchiveWindowReport {
    pub as_of_receipt_id: i64,
    pub sessions: Vec<NaiveDate>,
    pub missing_sessions: Vec<NaiveDate>,
}

impl ArchiveWindow {
    fn sessions(&self, c: &Config) -> std::result::Result<Vec<(NaiveDate, i64, i64)>, String> {
        if !(0..self.max_days).contains(&(self.to_session - self.from_session).num_days())
            || self.from_ms < 0
            || self.from_ms > self.to_ms
            || self.daily.is_some_and(|daily| !daily.validate())
        {
            return Err("candidate_archive_window_invalid".into());
        }
        let calendar = c
            .calendar_at(self.from_session)
            .map_err(|_| "candidate_archive_calendar_unavailable")?;
        let ist = chrono::FixedOffset::east_opt(19_800).expect("IST");
        let daily = self.daily.unwrap_or(DailyWindow {
            from_minute: 0,
            to_minute: 1440,
        });
        let mut sessions = Vec::new();
        for day in self
            .from_session
            .iter_days()
            .take_while(|d| *d <= self.to_session)
        {
            let date = ExchangeDate::parse(&day.to_string())
                .map_err(|_| "candidate_archive_calendar_unavailable")?;
            if calendar
                .hours(date)
                .map_err(|_| "candidate_archive_calendar_unavailable")?
                .is_none()
            {
                continue;
            }
            let midnight = day
                .and_hms_opt(0, 0, 0)
                .expect("midnight")
                .and_local_timezone(ist)
                .single()
                .expect("IST")
                .timestamp_millis();
            let from = self
                .from_ms
                .max(midnight + i64::from(daily.from_minute) * 60_000);
            let to = self
                .to_ms
                .min(midnight + i64::from(daily.to_minute) * 60_000 - 1);
            if from <= to {
                sessions.push((day, from, to));
            }
        }
        if sessions.is_empty() {
            return Err("candidate_archive_window_no_sessions".into());
        }
        Ok(sessions)
    }
}

/// Average daily volume per universe key over the 35 calendar days before `before`,
/// from the archive's prepared daily bars, mirroring the live history
/// preparation (`history_avg_daily_volume_min_sessions`, default 10). A name
/// without enough prepared sessions stays absent and its `rel_volume_tod` is
/// missing, exactly as live (#52).
pub(super) fn prepared_daily_volumes(
    db: &mut nivra_store::market_archive::ArchiveClient,
    keys: &[&str],
    before: NaiveDate,
) -> std::result::Result<BTreeMap<String, nivra_cli::strategy_archive::AverageDailyVolume>, String>
{
    let mut start = before;
    for _ in 0..35 {
        start = start.pred_opt().ok_or("candidate_archive_window_invalid")?;
    }
    let end = before
        .pred_opt()
        .ok_or("candidate_archive_window_invalid")?;
    let bars = nivra_store::market_archive::daily_bars(db, keys, Some(start), Some(end))
        .map_err(|_| "archive_quote_read_failed".to_string())?;
    let mut volumes = BTreeMap::<String, (f64, u32)>::new();
    for bar in bars {
        let entry = volumes.entry(bar.key).or_default();
        entry.0 += bar.volume as f64;
        entry.1 += 1;
    }
    Ok(volumes
        .into_iter()
        .filter(|(_, (sum, sessions))| *sessions >= 10 && *sum > 0.0)
        .map(|(key, (sum, sessions))| {
            (
                key,
                nivra_cli::strategy_archive::AverageDailyVolume {
                    average: sum / f64::from(sessions),
                    sessions,
                },
            )
        })
        .collect())
}

fn retain_pinned_receipts(ids: &mut Vec<(i64, i64)>, from: i64, to: i64, watermark: i64) {
    ids.retain(|&(received, id)| (from..=to).contains(&received) && id <= watermark);
}

/// One session of an archive window: its receipts in order and the
/// instruments its quotes resolve against.
struct SessionReceipts {
    to: i64,
    ids: Vec<(i64, i64)>,
    instruments: Vec<Instrument>,
}

/// An archive window ready to replay. Holds only receipt ids, the universe
/// and the manifest; quote bodies are read page by page by [`ArchiveLines`],
/// so memory does not grow with the window. The manifest pins no events
/// digest: the replay computes and reports it.
pub(crate) struct ArchiveTape {
    pub manifest: Vec<u8>,
    settings: crate::runtime::MarketArchiveSettings,
    sessions: Vec<SessionReceipts>,
}

/// Receipts read per archive query while streaming.
const PAGE: usize = 64;

pub(crate) fn archive_window_tape(
    c: &Config,
    window: &ArchiveWindow,
    capital: Amount,
) -> std::result::Result<(Option<ArchiveTape>, ArchiveWindowReport), String> {
    archive_window_tape_with(c, window, capital, |db, day| {
        nivra_store::market_archive::session_universe(db, day)
            .map_err(|_| "archive_quote_read_failed".to_string())?
            .ok_or_else(|| "candidate_archive_universe_unavailable".to_string())
    })
}

#[cfg(test)]
pub(crate) fn archive_window_tape_with_universe(
    c: &Config,
    window: &ArchiveWindow,
    capital: Amount,
    instruments: &[Instrument],
) -> std::result::Result<(Option<ArchiveTape>, ArchiveWindowReport), String> {
    archive_window_tape_with(c, window, capital, |_, _| Ok(instruments.to_vec()))
}

fn archive_window_tape_with(
    c: &Config,
    window: &ArchiveWindow,
    capital: Amount,
    mut resolve_universe: impl FnMut(
        &mut nivra_store::market_archive::ArchiveClient,
        NaiveDate,
    ) -> std::result::Result<Vec<Instrument>, String>,
) -> std::result::Result<(Option<ArchiveTape>, ArchiveWindowReport), String> {
    let settings = c.market_archive.as_ref().ok_or("archive_config_missing")?;
    let mut db =
        super::super::market_archive::connect(settings).map_err(|_| "archive_connection_failed")?;
    let latest = quote_watermark(&mut db).map_err(|_| "archive_quote_read_failed")?;
    let watermark = window.receipt_id.unwrap_or(latest);
    if !(0..=latest).contains(&watermark) {
        return Err("candidate_archive_watermark_invalid".into());
    }
    let mut report = ArchiveWindowReport {
        as_of_receipt_id: watermark,
        sessions: Vec::new(),
        missing_sessions: Vec::new(),
    };
    let mut sessions = Vec::new();
    let mut universe = BTreeMap::<String, Instrument>::new();
    let (mut max_gap_ms, mut previous_ms) = (0i64, None::<i64>);
    for (day, from, to) in window.sessions(c)? {
        report.sessions.push(day);
        let mut ids = quote_receipt_ids(&mut db, from, to, watermark, i64::MAX)
            .map_err(|_| "archive_quote_read_failed")?;
        // Keep the replay boundary local as well as in the archive query.
        retain_pinned_receipts(&mut ids, from, to, watermark);
        if ids.is_empty() {
            report.missing_sessions.push(day);
            continue;
        }
        let instruments = resolve_universe(&mut db, day)?;
        if instruments.is_empty() {
            return Err("candidate_archive_universe_unavailable".into());
        }
        for instrument in &instruments {
            let prior = universe
                .entry(instrument.key.clone())
                .or_insert_with(|| instrument.clone());
            if prior != instrument {
                return Err("candidate_archive_instrument_changed".into());
            }
        }
        for &(received, _) in &ids {
            if let Some(previous) = previous_ms {
                max_gap_ms = max_gap_ms.max(received.saturating_sub(previous));
            }
            previous_ms = Some(received);
        }
        sessions.push(SessionReceipts {
            to,
            ids,
            instruments,
        });
    }
    if sessions.is_empty() {
        return Ok((None, report));
    }
    let first = report.sessions[0];
    let last = *report.sessions.last().expect("nonempty sessions");
    // Prepared average volumes feed `rel_volume_tod` as the live history
    // preparation does (#52).
    let keys = universe.keys().map(String::as_str).collect::<Vec<_>>();
    let avg_daily_volumes = prepared_daily_volumes(&mut db, &keys, first)?;
    // Paper manifests use previous_session as the lower bound for event dates.
    let previous_session = if first < last {
        first
    } else {
        last.pred_opt().ok_or("candidate_execution_tape_invalid")?
    };
    let manifest = serde_json::to_vec(&json!({
        "schema":1,
        "session":last,
        "previous_session":previous_session,
        "capital":capital,
        "universe":universe.into_values().collect::<Vec<_>>(),
        "avg_daily_volumes":avg_daily_volumes,
        "synthetic":false,
        "max_observation_gap_ms":max_gap_ms.max(1),
        "paper_costs":null,
        "provenance":{
            "source":"market_archive_read_only",
            "archive_window":report,
            "research_capital_assumption":true,
            "research_costs_assumption":true,
            "account_funds_claim":false,
            "legacy_quote_purpose_unknown":0,
            "max_observation_gap_ms_semantics":"observed_max_receipt_gap_not_an_engine_tolerance"
        }
    }))
    .map_err(|_| "candidate_execution_tape_invalid".to_string())?;
    nivra_cli::strategy_archive::manifest_identity(&manifest)?;
    Ok((
        Some(ArchiveTape {
            manifest,
            settings: settings.clone(),
            sessions,
        }),
        report,
    ))
}

impl ArchiveTape {
    /// A fresh pass over the window's tape lines, on its own connection.
    pub(crate) fn lines(&self) -> std::result::Result<ArchiveLines<'_>, String> {
        let db = super::super::market_archive::connect(&self.settings)
            .map_err(|_| "archive_connection_failed")?;
        Ok(ArchiveLines {
            tape: self,
            db,
            session: 0,
            next: 0,
            index: None,
            pending: std::collections::VecDeque::new(),
        })
    }
}

/// The tape lines of an [`ArchiveTape`], read [`PAGE`] receipts at a time.
/// A receipt whose observations all postdate it yields no line, as before.
pub(crate) struct ArchiveLines<'a> {
    tape: &'a ArchiveTape,
    db: nivra_store::market_archive::ArchiveClient,
    session: usize,
    next: usize,
    index: Option<BTreeMap<&'a str, &'a Instrument>>,
    pending: std::collections::VecDeque<Vec<u8>>,
}

impl ArchiveLines<'_> {
    fn fill(&mut self) -> std::result::Result<(), String> {
        while self.pending.is_empty() {
            let Some(session) = self.tape.sessions.get(self.session) else {
                return Ok(());
            };
            if self.next >= session.ids.len() {
                (self.session, self.next, self.index) = (self.session + 1, 0, None);
                continue;
            }
            let index = self.index.get_or_insert_with(|| {
                session
                    .instruments
                    .iter()
                    .map(|i| (i.key.as_str(), i))
                    .collect()
            });
            let page = &session.ids[self.next..(self.next + PAGE).min(session.ids.len())];
            self.next += page.len();
            let bodies = quote_receipt_bodies(&mut self.db, page)
                .map_err(|_| "archive_quote_read_failed")?;
            for (&(received, _), raw) in page.iter().zip(bodies) {
                let mut receipt =
                    archived_receipt(index, received, Some(received), &raw, session.to)?;
                receipt.observations.retain(|o| {
                    o["quote"]["source"]
                        .as_i64()
                        .is_some_and(|source| source <= received)
                });
                if !receipt.observations.is_empty() {
                    let mut line = receipt_line(&receipt)?;
                    line.pop();
                    self.pending.push_back(line);
                }
            }
        }
        Ok(())
    }
}

impl Iterator for ArchiveLines<'_> {
    type Item = crate::runtime::Result<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Err(error) = self.fill() {
            // Stop after the first failure: a later page would skip receipts.
            self.session = self.tape.sessions.len();
            self.pending.clear();
            return Some(Err(error.into()));
        }
        self.pending.pop_front().map(Ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_receipts_reproduce_the_tape_after_appends() {
        let fixture = include_str!("../../../../../fixtures/strategy/events.jsonl");
        let rows = fixture
            .lines()
            .enumerate()
            .map(|(i, line)| {
                let event: Value = serde_json::from_str(line).unwrap();
                ((event["at"].as_i64().unwrap(), i as i64 + 1), event)
            })
            .collect::<BTreeMap<_, _>>();
        let from = rows.keys().next().unwrap().0;
        let tape_hash = |mut ids| {
            retain_pinned_receipts(&mut ids, from, from + 3_000, 3);
            let mut tape = ExecutionTapeBuilder::new(
                Amount::from_integer(5000),
                TapeLimits {
                    max_quote_events: 5,
                    max_observations: 100,
                    max_tape_bytes: 64_000,
                },
            )
            .unwrap();
            for id in ids {
                let event = &rows[&id];
                tape.push(QuoteReceipt {
                    at_ms: id.0,
                    receipt_ms: event["available_at"].as_i64().unwrap(),
                    kind: QuotePurposeV1::Protection,
                    observations: event["observations"].as_array().unwrap().clone(),
                })
                .unwrap();
            }
            let manifest: Value = serde_json::from_str(include_str!(
                "../../../../../fixtures/strategy/manifest.json"
            ))
            .unwrap();
            let universe = serde_json::from_value(manifest["universe"].clone()).unwrap();
            let day = manifest["session"].as_str().unwrap().parse().unwrap();
            tape.finish(day, None, universe, BTreeMap::new(), json!({}), true)
                .map(|tape| nivra_core::replay::digest(&tape.events))
                .unwrap()
        };
        let initial: Vec<_> = rows.keys().take(3).copied().collect();
        let hash = tape_hash(initial.clone());
        assert_ne!(hash, tape_hash(initial[..2].to_vec()));
        // The fourth receipt is inside the time window but its ID follows the pin.
        assert_eq!(hash, tape_hash(rows.keys().copied().collect()));
    }
}
