//! Sleeve performance: each session's result from its fixed daily basis and
//! completed-trade statistics, read without the controller's book connection.
use super::*;
use nivra_core::finance::Amount;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Deserialize)]
struct TradeFill {
    sleeve: String,
    instrument: Key,
    buy: bool,
    units: u64,
    fee: Amount,
    price: Amount,
    at: i64,
    slot: Option<String>,
}
#[derive(Deserialize)]
struct Key {
    key: String,
}
/// An option expiry settlement: it closes its lot like a sell.
#[derive(Deserialize)]
struct Settlement {
    at: i64,
    instrument: Key,
    units: u64,
    fee: Amount,
    cash: Amount,
}
/// A split, bonus or dividend applied to a held lot at rollover.
#[derive(Deserialize)]
struct Adjustment {
    at: i64,
    instrument_key: String,
    sleeve: String,
    units_before: u64,
    units_after: u64,
    cash_delta: Amount,
}
/// The book events a completed trade is folded from.
#[derive(Default, Deserialize)]
struct Ledger {
    #[serde(default)]
    fills: Vec<TradeFill>,
    #[serde(default)]
    settlements: Vec<Settlement>,
    #[serde(default)]
    corporate_adjustments: Vec<Adjustment>,
}
enum Event<'a> {
    Fill(&'a TradeFill),
    Settle(&'a Settlement),
    Adjust(&'a Adjustment),
}

/// One instrument's open position in a sleeve, from flat to flat.
struct Lot {
    units: u64,
    net: Amount,
    slot: Option<String>,
    /// When the fill that opened it landed.
    opened_at: i64,
    /// That fill's price, scaled through every later split or bonus so it
    /// reads against the lot's current units.
    opening_price: Amount,
}

/// The fill that opened a lot a sleeve still holds.
pub(super) struct Opening {
    pub units: u64,
    pub at: i64,
    pub price: Amount,
}

#[derive(Default)]
struct Trades {
    wins: Vec<f64>,
    losses: Vec<f64>,
    count: usize,
    fees: f64,
    slots: BTreeMap<String, f64>,
}
impl Trades {
    fn close(&mut self, lot: Lot, at: i64, session: &str) {
        self.count += 1;
        let result = lot.net.to_f64();
        if result > 0. {
            self.wins.push(result)
        }
        if result < 0. {
            self.losses.push(result)
        }
        if let Some(slot) = lot.slot
            && nivra_core::time::ist_date_opt(at).is_some_and(|d| d.to_string() == session)
        {
            *self.slots.entry(slot).or_default() += result;
        }
    }
}

/// Completed trades of `sleeve`.
fn trades(
    ledger: &Ledger,
    sleeve: &str,
    session: &str,
) -> std::result::Result<Trades, nivra_core::finance::FinancialError> {
    let mut totals = Trades::default();
    fold(ledger, sleeve, session, &mut totals)?;
    Ok(totals)
}

/// The fill that opened each lot `sleeve` still holds, keyed by instrument,
/// from the same fold as the completed trades. None when the book's events
/// cannot be read.
pub(super) fn openings(p: &Value, sleeve: &str) -> Option<BTreeMap<String, Opening>> {
    let ledger = Ledger::deserialize(p).ok()?;
    let open = fold(&ledger, sleeve, "", &mut Trades::default()).ok()?;
    Some(
        open.into_iter()
            .map(|(key, lot)| {
                let opening = Opening {
                    units: lot.units,
                    at: lot.opened_at,
                    price: lot.opening_price,
                };
                (key.to_owned(), opening)
            })
            .collect(),
    )
}

/// Fold `sleeve`'s book events into each instrument's run from flat to flat,
/// net of fees, with expiry settlements closing a lot and corporate actions
/// changing its units. Each completed lot goes to `totals`; the lots still
/// open are returned. A sale or settlement larger than the tracked lot (a
/// fill the book carried from before an adjustment it does not show) drops
/// that lot uncounted instead of failing every sleeve's statistics.
fn fold<'a>(
    ledger: &'a Ledger,
    sleeve: &str,
    session: &str,
    totals: &mut Trades,
) -> std::result::Result<BTreeMap<&'a str, Lot>, nivra_core::finance::FinancialError> {
    let mut events = ledger
        .fills
        .iter()
        .filter(|f| f.sleeve == sleeve)
        .map(|f| (f.at, 0, Event::Fill(f)))
        .chain(
            ledger
                .settlements
                .iter()
                .map(|s| (s.at, 1, Event::Settle(s))),
        )
        .chain(
            ledger
                .corporate_adjustments
                .iter()
                .filter(|a| a.sleeve == sleeve)
                .map(|a| (a.at, 2, Event::Adjust(a))),
        )
        .collect::<Vec<_>>();
    events.sort_by_key(|(at, kind, _)| (*at, *kind));
    let mut lots: BTreeMap<&str, Lot> = BTreeMap::new();
    for (at, _, event) in events {
        match event {
            Event::Fill(fill) => {
                totals.fees += fill.fee.to_f64();
                let gross = fill.price.checked_mul(Amount::from_unsigned(fill.units))?;
                let lot = lots.entry(&fill.instrument.key).or_insert(Lot {
                    units: 0,
                    net: Amount::ZERO,
                    slot: None,
                    opened_at: fill.at,
                    opening_price: fill.price,
                });
                lot.net = lot.net.checked_sub(fill.fee)?;
                lot.slot = fill.slot.clone();
                if fill.buy {
                    lot.units = lot.units.saturating_add(fill.units);
                    lot.net = lot.net.checked_sub(gross)?;
                } else if let Some(left) = lot.units.checked_sub(fill.units) {
                    lot.units = left;
                    lot.net = lot.net.checked_add(gross)?;
                    if left == 0
                        && let Some(lot) = lots.remove(fill.instrument.key.as_str())
                    {
                        totals.close(lot, at, session);
                    }
                } else {
                    lots.remove(fill.instrument.key.as_str());
                }
            }
            Event::Settle(s) => {
                let Some(lot) = lots.get_mut(s.instrument.key.as_str()) else {
                    continue;
                };
                totals.fees += s.fee.to_f64();
                match lot.units.checked_sub(s.units) {
                    Some(left) => {
                        lot.units = left;
                        lot.net = lot.net.checked_add(s.cash)?;
                        if left == 0
                            && let Some(lot) = lots.remove(s.instrument.key.as_str())
                        {
                            totals.close(lot, at, session);
                        }
                    }
                    None => {
                        lots.remove(s.instrument.key.as_str());
                    }
                }
            }
            Event::Adjust(a) => {
                let Some(lot) = lots.get_mut(a.instrument_key.as_str()) else {
                    continue;
                };
                lot.net = lot.net.checked_add(a.cash_delta)?;
                match lot
                    .units
                    .saturating_add(a.units_after)
                    .checked_sub(a.units_before)
                {
                    Some(units) if units > 0 && a.units_after > 0 => {
                        lot.units = units;
                        lot.opening_price = lot
                            .opening_price
                            .checked_mul(Amount::from_unsigned(a.units_before))?
                            .checked_div(Amount::from_unsigned(a.units_after))?;
                    }
                    _ => {
                        lots.remove(a.instrument_key.as_str());
                    }
                }
            }
        }
    }
    Ok(lots)
}

/// One session's daily row, as its `equity.sqlite` kept it. A day that could
/// not be read has every field null and shows as a gap.
#[derive(Clone, Default)]
pub(crate) struct Day {
    date: String,
    marks: Value,
    open: Value,
    transfers: Value,
    close: Value,
}

/// Sealed sessions never change, so each is read once per process. Keyed by
/// the session directory.
pub(crate) type DayCache = BTreeMap<std::path::PathBuf, Option<Day>>;

fn read_day(dir: &Path, date: &str) -> crate::Result<Option<Day>> {
    let file = dir.join("equity.sqlite");
    if !file.try_exists()? {
        return Ok(None);
    }
    let db = Connection::open_with_flags(
        file,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(std::time::Duration::from_millis(100))?;
    let modern: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='sleeve_day')",
        [],
        |r| r.get(0),
    )?;
    let json = |raw: Option<String>| -> crate::Result<Value> {
        Ok(raw
            .map(|r| serde_json::from_str(&r))
            .transpose()?
            .unwrap_or(Value::Null))
    };
    if modern
        && let Some((marks, open, transfers, close)) = db
            .query_row(
                "SELECT marks,opening,transfers,close FROM sleeve_day WHERE session=?",
                [date],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?
    {
        return Ok(Some(Day {
            date: date.into(),
            marks: json(marks)?,
            open: json(open)?,
            transfers: json(transfers)?,
            close: json(close)?,
        }));
    }
    let has_sleeves: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('equity_point') WHERE name='sleeves')",
        [],
        |r| r.get(0),
    )?;
    if !has_sleeves {
        return Ok(None);
    }
    let raw = db
        .query_row(
            "SELECT sleeves FROM equity_point WHERE session=? AND sleeves IS NOT NULL ORDER BY at DESC LIMIT 1",
            [date],
            |r| r.get(0),
        )
        .optional()?;
    raw.map(|raw: String| -> crate::Result<Day> {
        Ok(Day {
            date: date.into(),
            marks: serde_json::from_str(&raw)?,
            ..Day::default()
        })
    })
    .transpose()
}

fn history(root: &Path, session: &str, cache: &Mutex<DayCache>) -> crate::Result<Vec<Day>> {
    let mut dates = vec![];
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.len() == 10
            && name.parse::<NaiveDate>().is_ok()
            && name.as_str() < session
            && entry.file_type()?.is_dir()
        {
            dates.push(name)
        }
    }
    dates.sort_unstable();
    let dates = &dates[dates.len().saturating_sub(366)..];
    let mut cache = cache.lock().map_err(|_| "performance_cache_unavailable")?;
    cache.retain(|dir, _| {
        dir.parent() == Some(root)
            && dir
                .file_name()
                .is_some_and(|n| dates.iter().any(|d| n == d.as_str()))
    });
    let mut out = vec![];
    for date in dates {
        let dir = root.join(date);
        let day = match cache.get(&dir) {
            Some(day) => day.clone(),
            None => match read_day(&dir, date) {
                Ok(day) => {
                    cache.insert(dir, day.clone());
                    day
                }
                // A busy or unreadable day is a gap this time, read again next time.
                Err(_) => Some(Day {
                    date: date.clone(),
                    ..Day::default()
                }),
            },
        };
        out.extend(day);
    }
    Ok(out)
}
fn number(v: &Value) -> Option<f64> {
    v.as_str()
        .and_then(|s| s.parse::<Amount>().ok())
        .map(Amount::to_f64)
        .or_else(|| v.as_f64())
}

fn performance(row: &Value, days: &[Day], ledger: &Ledger, session: &str) -> Option<Value> {
    let sleeve = row["sleeve"].as_str()?;
    let capital = number(&row["capital"])?;
    // Drawdown is the deepest fall of the summed daily results from their
    // peak, starting at the first day's opening, so a transfer or a new
    // allocation is never a fall.
    let (mut cumulative, mut peak, mut drawdown) = (0_f64, 0_f64, 0_f64);
    let mut previous = None;
    let mut daily = vec![];
    let mut results = vec![];
    for day in days {
        let close = number(&day.close[sleeve]).or_else(|| number(&day.marks[sleeve]["equity"]));
        let opening = number(&day.open[sleeve]).or(previous);
        let moved = number(&day.transfers[sleeve]).unwrap_or(0.);
        let net = close.zip(opening).map(|(c, o)| c - o - moved);
        if let Some(net) = net {
            cumulative += net;
            peak = peak.max(cumulative);
            drawdown = drawdown.max(peak - cumulative);
        }
        daily.push(json!({"date":day.date,"equity":close,"net":net}));
        results.push(net);
        previous = close;
    }
    let five = results
        .len()
        .checked_sub(5)
        .and_then(|i| results[i..].iter().copied().sum::<Option<f64>>());
    let avg = |xs: &[f64]| (!xs.is_empty()).then(|| xs.iter().sum::<f64>() / xs.len() as f64);
    let today = results.last().copied().flatten();
    let since = number(&row["pnl"]);
    let pct = |net: Option<f64>| net.filter(|_| capital > 0.).map(|v| v * 100. / capital);
    let mut out = json!({
        "sleeve":sleeve,"daily":daily,"today":today,"five":five,"since_start":since,
        "return_pct":{"today":pct(today),"five":pct(five),"since_start":pct(since)},
        "drawdown":drawdown,"fees":null,"trades":null,"win_rate":null,
        "avg_win":null,"avg_loss":null,"slot_net":{}
    });
    // One sleeve's unreadable trade record blanks its own statistics only.
    match trades(ledger, sleeve, session) {
        Ok(t) => {
            out["fees"] = json!(t.fees);
            out["trades"] = json!(t.count);
            out["win_rate"] =
                json!((t.count > 0).then(|| 100. * t.wins.len() as f64 / t.count as f64));
            out["avg_win"] = json!(avg(&t.wins));
            out["avg_loss"] = json!(avg(&t.losses));
            out["slot_net"] = json!(t.slots);
        }
        Err(_) => eprintln!("sleeve_trades_unavailable sleeve={sleeve}"),
    }
    Some(out)
}

pub(super) fn read(
    head: &str,
    root: Option<&Path>,
    view: &Arc<Mutex<Value>>,
    cache: &Mutex<DayCache>,
) -> Response {
    let result = (|| -> std::result::Result<Value, &'static str> {
        let (rows, raw, session) = {
            let view = view.lock().map_err(|_| "view_unavailable")?;
            let p = &view["portfolio"];
            (
                view["sleeves"].as_array().cloned().unwrap_or_default(),
                json!({"fills":p["fills"],"settlements":p["settlements"],"corporate_adjustments":p["corporate_adjustments"]}),
                view["authorized_session"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            )
        };
        if rows.is_empty() {
            return Ok(json!({"v":1,"rows":[]}));
        }
        let raw = match raw {
            Value::Object(m) => {
                Value::Object(m.into_iter().filter(|(_, v)| !v.is_null()).collect())
            }
            other => other,
        };
        let ledger: Ledger =
            serde_json::from_value(raw).map_err(|_| "performance_ledger_invalid")?;
        let mut days = match root.and_then(Path::parent) {
            Some(dir) => {
                history(dir, &session, cache).map_err(|_| "performance_history_unavailable")?
            }
            None => vec![],
        };
        let mut day = Day {
            date: session.clone(),
            ..Day::default()
        };
        for row in &rows {
            if let Some(id) = row["sleeve"].as_str() {
                day.marks[id]["equity"] = row["equity"].clone();
                day.open[id] = row["opening_equity"].clone();
                day.transfers[id] = row["day_transfers"].clone();
            }
        }
        days.push(day);
        let rows = rows
            .iter()
            .map(|r| performance(r, &days, &ledger, &session).ok_or("performance_row_invalid"))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(json!({"v":1,"rows":rows}))
    })();
    match result {
        Ok(body) => json_reply(head, body),
        Err(reason) => error("503 Service Unavailable", reason),
    }
}
