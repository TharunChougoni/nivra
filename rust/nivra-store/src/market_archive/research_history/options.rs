//! Option minute bars of one usable session and expiry. A session is usable
//! only when the loader's comparison with NSE's daily files passed, so a
//! reader can never replay a session that release marked unusable.
use super::{ReleaseInfo, ReleaseRef, Result, read_only, resolve_in, session_bounds};
use crate::market_archive::Client;
use chrono::NaiveDate;
use nivra_core::quant::OptionKind;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, time::Duration};

/// One session of one expiry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OptionSessionRef {
    pub session: NaiveDate,
    pub expiry: NaiveDate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HistoryOptionContract {
    pub contract_id: i32,
    pub strike_paise: i64,
    pub kind: OptionKind,
}

/// One minute of one contract. `contract` indexes `OptionSessionData::contracts`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HistoryOptionBar {
    pub contract: usize,
    /// Start of the minute, Unix milliseconds.
    pub bar_ms: i64,
    pub open: i64,
    pub high: i64,
    pub low: i64,
    pub close: i64,
    pub volume: i64,
    /// `None` when the source did not carry open interest.
    pub oi: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HistoryIndexBar {
    pub bar_ms: i64,
    pub open: i64,
    pub high: i64,
    pub low: i64,
    pub close: i64,
}

/// Everything one usable session holds for one expiry, read in one snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OptionSessionData {
    pub release: ReleaseInfo,
    pub underlying: String,
    pub session: OptionSessionRef,
    /// The official lot size of this expiry on this session.
    pub lot_size: u32,
    /// Ordered by strike, then calls before puts.
    pub contracts: Vec<HistoryOptionContract>,
    /// Ordered by minute, then contract.
    pub bars: Vec<HistoryOptionBar>,
    /// The underlying index's minutes of the session, in order.
    pub index_bars: Vec<HistoryIndexBar>,
}

fn validate_underlying(underlying: &str) -> Result<()> {
    if underlying.is_empty()
        || underlying.len() > 32
        || !underlying
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return Err("research_history_underlying_invalid".into());
    }
    Ok(())
}

/// The usable session-expiries of an underlying with a session in
/// `from ..= to`, in order.
pub fn usable_option_sessions(
    db: &mut Client,
    release: &ReleaseRef,
    underlying: &str,
    (from, to): (NaiveDate, NaiveDate),
    budget: Duration,
) -> Result<(ReleaseInfo, Vec<OptionSessionRef>)> {
    validate_underlying(underlying)?;
    let mut tx = read_only(db, budget)?;
    let info = resolve_in(&mut tx, release, Some("minute"))?;
    let sessions = tx
        .query(
            "SELECT session, expiry FROM research_history.option_sessions
             WHERE release_id = $1 AND underlying = $2 AND usable
               AND session BETWEEN $3 AND $4
             ORDER BY session, expiry",
            &[&info.release_id, &underlying, &from, &to],
        )?
        .into_iter()
        .map(|row| OptionSessionRef {
            session: row.get(0),
            expiry: row.get(1),
        })
        .collect();
    tx.commit()?;
    Ok((info, sessions))
}

/// Read one usable session of one expiry. A session the release marked
/// unusable, or one it does not hold, is refused.
pub fn option_session_data(
    db: &mut Client,
    release: &ReleaseRef,
    underlying: &str,
    session: OptionSessionRef,
    budget: Duration,
) -> Result<OptionSessionData> {
    validate_underlying(underlying)?;
    let (start, end) = session_bounds(session.session)?;
    let mut tx = read_only(db, budget)?;
    let info = resolve_in(&mut tx, release, Some("minute"))?;
    let release_id = info.release_id;
    let usable: bool = tx
        .query_opt(
            "SELECT usable FROM research_history.option_sessions
             WHERE release_id = $1 AND underlying = $2 AND session = $3 AND expiry = $4",
            &[&release_id, &underlying, &session.session, &session.expiry],
        )?
        .ok_or("research_history_option_session_missing")?
        .get(0);
    if !usable {
        return Err("research_history_option_session_unusable".into());
    }
    let lot_size: i32 = tx
        .query_opt(
            "SELECT lot_size FROM research_history.option_lots
             WHERE release_id = $1 AND underlying = $2 AND session = $3 AND expiry = $4",
            &[&release_id, &underlying, &session.session, &session.expiry],
        )?
        .ok_or("research_history_option_lot_missing")?
        .get(0);
    let mut contracts = Vec::new();
    let mut index = BTreeMap::new();
    for row in tx.query(
        "SELECT contract_id, strike_paise, option_type FROM research_history.option_contracts
         WHERE release_id = $1 AND underlying = $2 AND expiry = $3
         ORDER BY strike_paise, option_type",
        &[&release_id, &underlying, &session.expiry],
    )? {
        let kind = match row.get::<_, &str>(2) {
            "CE" => OptionKind::Call,
            "PE" => OptionKind::Put,
            _ => return Err("research_history_option_type_invalid".into()),
        };
        index.insert(row.get::<_, i32>(0), contracts.len());
        contracts.push(HistoryOptionContract {
            contract_id: row.get(0),
            strike_paise: i64::from(row.get::<_, i32>(1)),
            kind,
        });
    }
    let ids = index.keys().copied().collect::<Vec<_>>();
    let mut bars = tx
        .query(
            "SELECT contract_id, bar_ms, o, h, l, c, volume, oi
             FROM research_history.option_minute_bars
             WHERE release_id = $1 AND contract_id = ANY($2) AND bar_ms >= $3 AND bar_ms < $4",
            &[&release_id, &ids, &start, &end],
        )?
        .into_iter()
        .map(|row| -> Result<_> {
            Ok(HistoryOptionBar {
                contract: *index
                    .get(&row.get::<_, i32>(0))
                    .ok_or("research_history_option_contract_missing")?,
                bar_ms: row.get(1),
                open: i64::from(row.get::<_, i32>(2)),
                high: i64::from(row.get::<_, i32>(3)),
                low: i64::from(row.get::<_, i32>(4)),
                close: i64::from(row.get::<_, i32>(5)),
                volume: row.get(6),
                oi: row.get(7),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    bars.sort_unstable_by_key(|bar| (bar.bar_ms, bar.contract));
    let index_bars = tx
        .query(
            "SELECT bar_ms, o, h, l, c FROM research_history.index_minute_bars
             WHERE release_id = $1 AND underlying = $2 AND bar_ms >= $3 AND bar_ms < $4
             ORDER BY bar_ms",
            &[&release_id, &underlying, &start, &end],
        )?
        .into_iter()
        .map(|row| HistoryIndexBar {
            bar_ms: row.get(0),
            open: i64::from(row.get::<_, i32>(1)),
            high: i64::from(row.get::<_, i32>(2)),
            low: i64::from(row.get::<_, i32>(3)),
            close: i64::from(row.get::<_, i32>(4)),
        })
        .collect();
    tx.commit()?;
    Ok(OptionSessionData {
        release: info,
        underlying: underlying.to_owned(),
        session,
        lot_size: u32::try_from(lot_size).map_err(|_| "research_history_option_lot_invalid")?,
        contracts,
        bars,
        index_bars,
    })
}
