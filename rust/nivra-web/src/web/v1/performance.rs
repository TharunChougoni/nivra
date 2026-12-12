//! Read display history without taking the controller's book connection.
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

#[derive(Default)]
struct Trades {
    wins: Vec<f64>,
    losses: Vec<f64>,
    count: usize,
    fees: f64,
    slots: BTreeMap<String, f64>,
}
fn trades(fills: &[TradeFill], sleeve: &str, session: &str) -> crate::Result<Trades> {
    let mut lots = BTreeMap::new();
    let mut totals = Trades::default();
    for fill in fills.iter().filter(|f| f.sleeve == sleeve) {
        let (units, net) = lots
            .entry(&fill.instrument.key)
            .or_insert((0_u64, Amount::ZERO));
        totals.fees += fill.fee.to_f64();
        let gross = fill.price.checked_mul(Amount::from_unsigned(fill.units))?;
        *net = net.checked_sub(fill.fee)?;
        if fill.buy {
            *units = units
                .checked_add(fill.units)
                .ok_or("trade_quantity_invalid")?;
            *net = net.checked_sub(gross)?;
        } else {
            *units = units
                .checked_sub(fill.units)
                .ok_or("trade_quantity_invalid")?;
            *net = net.checked_add(gross)?;
            if *units == 0 {
                totals.count += 1;
                let result = net.to_f64();
                if result > 0. {
                    totals.wins.push(result)
                }
                if result < 0. {
                    totals.losses.push(result)
                }
                if let Some(slot) = &fill.slot
                    && chrono::DateTime::from_timestamp_millis(fill.at).is_some_and(|at| {
                        (at + chrono::Duration::minutes(330))
                            .date_naive()
                            .to_string()
                            == session
                    })
                {
                    *totals.slots.entry(slot.clone()).or_default() += result;
                }
                *net = Amount::ZERO;
            }
        }
    }
    Ok(totals)
}

#[derive(Default)]
struct Day {
    date: String,
    values: Value,
    open: Value,
}
fn history(root: &Path, session: &str) -> crate::Result<Vec<Day>> {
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
    let mut out = vec![];
    for date in dates.into_iter().rev().take(366) {
        let file = root.join(&date).join("equity.sqlite");
        if !file.try_exists()? {
            continue;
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
        if modern && let Some((values,open))=db.query_row("SELECT marks,opening FROM sleeve_day WHERE session=?",[&date],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).optional()?{
            out.push(Day{date,values:serde_json::from_str(&values)?,open:serde_json::from_str(&open)?});
        } else if db.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('equity_point') WHERE name='sleeves')",[],|r|r.get::<_,bool>(0))? && let Some(raw)=db.query_row("SELECT sleeves FROM equity_point WHERE session=? AND sleeves IS NOT NULL ORDER BY at DESC LIMIT 1",[&date],|r|r.get::<_,String>(0)).optional()?{
            out.push(Day{date,values:serde_json::from_str(&raw)?,..Day::default()});
        }
    }
    out.reverse();
    Ok(out)
}
fn number(v: &Value) -> Option<f64> {
    v.as_str()
        .and_then(|s| s.parse::<Amount>().ok())
        .map(Amount::to_f64)
        .or_else(|| v.as_f64())
}

fn performance(
    row: &Value,
    days: &[Day],
    fills: &[TradeFill],
    session: &str,
) -> crate::Result<Value> {
    let sleeve = row["sleeve"].as_str().ok_or("sleeve_missing")?;
    let capital = number(&row["capital"]).ok_or("capital_missing")?;
    let mut peak = capital;
    let mut drawdown = 0_f64;
    let mut previous = None;
    let mut daily = vec![];
    let mut results = vec![];
    for (i, day) in days.iter().enumerate() {
        // The next opening baseline carries the sealed close, including fills
        // after the last 15 second sample.
        let close = days
            .get(i + 1)
            .and_then(|next| number(&next.open[sleeve]))
            .or_else(|| number(&day.values[sleeve]["equity"]));
        let opening = number(&day.open[sleeve]).or(previous);
        let net = close.zip(opening).map(|(c, o)| c - o);
        if let Some(o) = opening {
            peak = peak.max(o);
        }
        if let Some(c) = close {
            peak = peak.max(c);
            drawdown = drawdown.max(peak - c);
        }
        daily.push(json!({"date":day.date,"equity":close,"net":net}));
        results.push(net);
        previous = close;
    }
    let five = results
        .len()
        .checked_sub(5)
        .and_then(|i| results[i..].iter().copied().sum::<Option<f64>>());
    let t = trades(fills, sleeve, session)?;
    let avg = |xs: &[f64]| (!xs.is_empty()).then(|| xs.iter().sum::<f64>() / xs.len() as f64);
    let today = results.last().copied().flatten();
    let since = number(&row["pnl"]);
    let pct = |net: Option<f64>| net.filter(|_| capital > 0.).map(|v| v * 100. / capital);
    Ok(json!({
        "sleeve":sleeve,"daily":daily,"today":today,"five":five,"since_start":since,
        "return_pct":{"today":pct(today),"five":pct(five),"since_start":pct(since)},
        "drawdown":drawdown,"fees":t.fees,"trades":t.count,
        "win_rate":(t.count>0).then(||100.*t.wins.len() as f64/t.count as f64),
        "avg_win":avg(&t.wins),"avg_loss":avg(&t.losses),"slot_net":t.slots
    }))
}

pub(super) fn read(head: &str, root: Option<&Path>, view: &Arc<Mutex<Value>>) -> Response {
    let result = (|| -> crate::Result<Value> {
        let (rows, raw, session) = {
            let view = view.lock().map_err(|_| "view_unavailable")?;
            (
                view["sleeves"].as_array().cloned().unwrap_or_default(),
                view["portfolio"]["fills"].clone(),
                view["authorized_session"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            )
        };
        if rows.is_empty() {
            return Ok(json!({"v":1,"rows":[]}));
        }
        let fills: Vec<TradeFill> = serde_json::from_value::<Option<_>>(raw)?.unwrap_or_default();
        let mut days = match root.and_then(Path::parent) {
            Some(dir) => history(dir, &session)?,
            None => vec![],
        };
        let mut day = Day {
            date: session.clone(),
            ..Day::default()
        };
        for row in &rows {
            if let Some(id) = row["sleeve"].as_str() {
                day.values[id]["equity"] = row["equity"].clone();
                day.open[id] = row["opening_equity"].clone();
            }
        }
        days.push(day);
        let rows = rows
            .iter()
            .map(|r| performance(r, &days, &fills, &session))
            .collect::<crate::Result<Vec<_>>>()?;
        Ok(json!({"v":1,"rows":rows}))
    })();
    match result {
        Ok(body) => json_reply(head, body),
        Err(_) => error("503 Service Unavailable", "performance_unavailable"),
    }
}
