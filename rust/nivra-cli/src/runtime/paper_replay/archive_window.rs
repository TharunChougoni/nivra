use super::*;
use nivra_core::{
    corporate::{AppliedActions, PriceBasis, RecordedAction, adjust_paise, applied_for},
    execution::{BidLevel, Quote},
    finance::{Amount, CashOrderGrid, Price},
    historical::{Event, EventKind, Observation},
    time::ExchangeDate,
};
use nivra_store::market_archive::{
    QuoteReplayRows, ReplayQuote, corporate_actions, quote_replay_coverage, quote_watermark,
};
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
    /// The price scale the tape carries. The default restates the window using
    /// the recorded corporate actions inside it.
    pub price_basis: PriceBasis,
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

struct SessionQuotes {
    from: i64,
    to: i64,
    instruments: BTreeMap<String, Instrument>,
}

/// A pinned archive window. The iterator holds one SQL page and one receipt.
pub(crate) struct ArchiveTape {
    pub manifest: Vec<u8>,
    settings: crate::runtime::MarketArchiveSettings,
    sessions: Vec<SessionQuotes>,
    watermark: i64,
    /// The recorded actions every receipt before its ex-date is restated by.
    actions: BTreeMap<String, Vec<RecordedAction>>,
}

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
        let Some(coverage) = quote_replay_coverage(&mut db, from, to, watermark)
            .map_err(|_| "archive_quote_read_failed")?
        else {
            report.missing_sessions.push(day);
            continue;
        };
        if coverage.backfill_required {
            return Err("archive_quote_backfill_required".into());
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
        if let Some(previous) = previous_ms {
            max_gap_ms = max_gap_ms.max(coverage.first_ms.saturating_sub(previous));
        }
        max_gap_ms = max_gap_ms.max(coverage.max_gap_ms);
        previous_ms = Some(coverage.last_ms);
        sessions.push(SessionQuotes {
            from,
            to,
            instruments: instruments
                .into_iter()
                .map(|i| (i.key.clone(), i))
                .collect(),
        });
    }
    if sessions.is_empty() {
        return Ok((None, report));
    }
    let first = report.sessions[0];
    let last = *report.sessions.last().expect("nonempty sessions");
    // The window's recorded actions restate every receipt printed before the
    // ex-date, so a split reads as continuity rather than a 50% drop.
    let keys = universe.keys().map(String::as_str).collect::<Vec<_>>();
    let recorded = corporate_actions(&mut db, &keys, first, last)
        .map_err(|_| "archive_quote_read_failed".to_string())?;
    let recorded = recorded
        .iter()
        .map(|row| {
            row.action()
                .map_err(|_| "corporate_action_rule_mismatch".to_string())
        })
        .collect::<std::result::Result<Vec<_>, String>>()?;
    let applied = applied_for(window.price_basis, &recorded).map_err(str::to_string)?;
    let summary = AppliedActions::of(applied);
    let mut actions = BTreeMap::<String, Vec<RecordedAction>>::new();
    for action in applied {
        actions
            .entry(action.key.clone())
            .or_default()
            .push(action.clone());
    }
    // Prepared average volumes feed `rel_volume_tod` as the live history
    // preparation does (#52).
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
        "execution":{
            "session_start_minute":c.execution.session_start_minute,
            "session_end_minute":c.execution.session_end_minute
        },
        "provenance":{
            "source":"market_archive_read_only",
            "archive_window":report,
            "corporate_actions":{
                "price_basis":window.price_basis.as_str(),
                "count":summary.count,
                "ex_dates":summary.ex_dates,
                "kinds":summary.kinds
            },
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
            watermark,
            actions,
        }),
        report,
    ))
}

impl ArchiveTape {
    pub(crate) fn events(&self) -> std::result::Result<ArchiveEvents<'_>, String> {
        let db = super::super::market_archive::connect(&self.settings)
            .map_err(|_| "archive_connection_failed")?;
        Ok(ArchiveEvents {
            tape: self,
            rows: QuoteReplayRows::new(db),
            session: 0,
            started: false,
            next: None,
            circuits: BTreeMap::new(),
        })
    }
}

pub(crate) struct ArchiveEvents<'a> {
    tape: &'a ArchiveTape,
    rows: QuoteReplayRows,
    session: usize,
    started: bool,
    next: Option<ReplayQuote>,
    /// The last REST circuit bands per key. A pushed frame carries none, and a
    /// screening receipt must not erase a band a live screen already knew.
    circuits: BTreeMap<String, (i64, i64)>,
}

impl ArchiveEvents<'_> {
    fn read_event(&mut self) -> std::result::Result<Option<Event>, &'static str> {
        let failed = |_| "archive_quote_read_failed";
        while let Some(session) = self.tape.sessions.get(self.session) {
            if !self.started {
                self.rows
                    .start_session(session.from, session.to, self.tape.watermark)
                    .map_err(failed)?;
                self.started = true;
            }
            let first = match self.next.take() {
                Some(row) => Some(row),
                None => self.rows.next_row().map_err(failed)?,
            };
            let Some(mut row) = first else {
                self.session += 1;
                self.started = false;
                continue;
            };
            let receipt_id = row.receipt_id;
            let sha256: String = row
                .receipt_sha256
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let mut event = Event {
                at: row.receipt_ms,
                available_at: row.receipt_ms,
                kind: if row.screening {
                    EventKind::Screen
                } else {
                    EventKind::Protection
                },
                observations: Vec::new(),
            };
            loop {
                let actions = self
                    .tape
                    .actions
                    .get(&row.key)
                    .map_or([].as_slice(), Vec::as_slice);
                let instrument = session.instruments.get(&row.key).cloned();
                let circuits = self.circuits(&row);
                if let Some(i) = instrument
                    && let Some(observation) =
                        replay_observation(row, &i, &sha256, circuits, actions)?
                {
                    event.observations.push(observation);
                }
                match self.rows.next_row().map_err(failed)? {
                    Some(next) if next.receipt_id == receipt_id && next.receipt_ms == event.at => {
                        row = next;
                    }
                    next => {
                        self.next = next;
                        break;
                    }
                }
            }
            if !event.observations.is_empty() {
                // Rows arrive in receipt order; keys order them within one.
                event.observations.sort_by(|a, b| a.key.cmp(&b.key));
                return Ok(Some(event));
            }
        }
        Ok(None)
    }
}

impl ArchiveEvents<'_> {
    fn circuits(&mut self, row: &ReplayQuote) -> (i64, i64) {
        match (row.lower_circuit, row.upper_circuit) {
            (Some(lower), Some(upper)) => {
                self.circuits.insert(row.key.clone(), (lower, upper));
                (lower, upper)
            }
            _ => self.circuits.get(&row.key).copied().unwrap_or((0, 0)),
        }
    }
}

impl Iterator for ArchiveEvents<'_> {
    type Item = Result<Event>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.read_event() {
            Ok(event) => event.map(Ok),
            Err(error) => {
                self.session = self.tape.sessions.len();
                Some(Err(error.into()))
            }
        }
    }
}

/// A pushed frame's deeper bids only reach the tape when the live book could
/// have executed on them: on the tick grid and no higher than the touch.
fn replay_deeper_bids(row: &ReplayQuote, i: &Instrument, bid: Price) -> Vec<BidLevel> {
    let grid = CashOrderGrid::new(1, i.tick).ok();
    let mut previous = bid;
    row.deeper_bids
        .iter()
        .filter_map(|level| {
            let price = Price::try_from(Amount::from_paise(level.price)).ok()?;
            let units = u64::try_from(level.units).ok().filter(|units| *units > 0)?;
            if price > previous
                || grid
                    .as_ref()
                    .is_none_or(|grid| grid.validate(1, price).is_err())
            {
                return None;
            }
            previous = price;
            Some(BidLevel { price, units })
        })
        .take(4)
        .collect()
}

fn replay_observation(
    row: ReplayQuote,
    i: &Instrument,
    sha256: &str,
    circuits: (i64, i64),
    actions: &[RecordedAction],
) -> std::result::Result<Option<Observation>, &'static str> {
    let day = nivra_core::autoresearch::ist_day(row.receipt_ms);
    let price = |paise: i64| -> std::result::Result<Amount, &'static str> {
        Ok(Amount::from_paise(adjust_paise(paise, day, actions)?))
    };
    let Ok(bid) = price(row.bid)
        .and_then(|amount| Price::try_from(amount).map_err(|_| "corporate_action_price_invalid"))
    else {
        return Ok(None);
    };
    let Ok(ask) = price(row.ask)
        .and_then(|amount| Price::try_from(amount).map_err(|_| "corporate_action_price_invalid"))
    else {
        return Ok(None);
    };
    let grid = CashOrderGrid::new(1, i.tick).map_err(|_| "corporate_action_price_invalid")?;
    if bid > ask || grid.validate(1, bid).is_err() || grid.validate(1, ask).is_err() {
        return Ok(None);
    }
    let deeper_bids = replay_deeper_bids(&row, i, bid);
    let (Some(bid_qty), Some(ask_qty), Ok(volume)) = (
        u64::try_from(row.bid_qty).ok(),
        u64::try_from(row.ask_qty).ok(),
        u64::try_from(row.volume),
    ) else {
        return Ok(None);
    };
    let session_vwap = row
        .fields
        .session_vwap
        .map(|vwap| {
            let paise = (vwap * 100.0).round();
            if !(1.0..i64::MAX as f64).contains(&paise) {
                return Err("corporate_action_price_invalid");
            }
            Ok(adjust_paise(paise as i64, day, actions)? as f64 / 100.0)
        })
        .transpose()?;
    // A pushed frame carries no circuit bands; it reuses the last REST read's,
    // which a split must restate the same way as a price.
    let band = |raw: Option<i64>, fallback: i64| -> std::result::Result<Amount, &'static str> {
        price(raw.filter(|value| *value > 0).unwrap_or(fallback))
    };
    Ok(Some(Observation {
        key: row.key,
        quote: Quote {
            bid,
            ask,
            bid_units: bid_qty,
            deeper_bids,
            ask_units: ask_qty,
            source: row.source_ms,
            receipt: row.receipt_ms,
        },
        lower_circuit_limit: band(row.lower_circuit, circuits.0)?,
        upper_circuit_limit: band(row.upper_circuit, circuits.1)?,
        volume,
        session_vwap,
        total_buy_quantity: row.fields.total_buy_qty.and_then(|qty| qty.try_into().ok()),
        total_sell_quantity: row
            .fields
            .total_sell_qty
            .and_then(|qty| qty.try_into().ok()),
        archive_sha256: Some(sha256.to_owned()),
        event_at_ms: None,
        available_at_ms: None,
        purpose: Some(
            if row.screening {
                "scanner"
            } else {
                "execution_or_protection"
            }
            .into(),
        ),
    }))
}
