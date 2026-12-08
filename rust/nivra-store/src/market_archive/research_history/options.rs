//! Option minute bars of one usable session and expiry. A session is usable
//! only when the loader's comparison with NSE's daily files passed, so a
//! reader can never replay a session that release marked unusable.
use super::{ReleaseInfo, ReleaseRef, Result, read_only, resolve_in, session_bounds};
use crate::market_archive::Client;
use chrono::NaiveDate;
use nivra_core::quant::OptionKind;
use postgres::{Statement, Transaction};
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
    window: (NaiveDate, NaiveDate),
    budget: Duration,
) -> Result<(ReleaseInfo, Vec<OptionSessionRef>)> {
    let mut reader = OptionSessionReader::open(db, release, underlying, budget)?;
    let sessions = reader.sessions(window)?;
    Ok((reader.finish()?, sessions))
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
    let mut reader = OptionSessionReader::open(db, release, underlying, budget)?;
    let data = reader.read(session)?;
    reader.finish()?;
    Ok(data)
}

/// One release's option sessions of one underlying, read in one
/// repeatable-read snapshot with statements prepared once. A backtest lists
/// and reads every session through it instead of opening a transaction and
/// resolving the release for each one. `budget` bounds each statement.
pub struct OptionSessionReader<'a> {
    tx: Transaction<'a>,
    info: ReleaseInfo,
    underlying: String,
    session: Statement,
    contracts: Statement,
    bars: Statement,
    index_bars: Statement,
}

impl<'a> OptionSessionReader<'a> {
    pub fn open(
        db: &'a mut Client,
        release: &ReleaseRef,
        underlying: &str,
        budget: Duration,
    ) -> Result<Self> {
        validate_underlying(underlying)?;
        let mut tx = read_only(db, budget)?;
        let info = resolve_in(&mut tx, release, Some("minute"))?;
        let session = tx.prepare(
            "SELECT s.usable, l.lot_size FROM research_history.option_sessions s
             LEFT JOIN research_history.option_lots l
               ON l.release_id = s.release_id AND l.underlying = s.underlying
              AND l.session = s.session AND l.expiry = s.expiry
             WHERE s.release_id = $1 AND s.underlying = $2 AND s.session = $3 AND s.expiry = $4",
        )?;
        let contracts = tx.prepare(
            "SELECT contract_id, strike_paise, option_type FROM research_history.option_contracts
             WHERE release_id = $1 AND underlying = $2 AND expiry = $3
             ORDER BY strike_paise, option_type",
        )?;
        let bars = tx.prepare(
            "SELECT contract_id, bar_ms, o, h, l, c, volume, oi
             FROM research_history.option_minute_bars
             WHERE release_id = $1 AND contract_id = ANY($2) AND bar_ms >= $3 AND bar_ms < $4",
        )?;
        let index_bars = tx.prepare(
            "SELECT bar_ms, o, h, l, c FROM research_history.index_minute_bars
             WHERE release_id = $1 AND underlying = $2 AND bar_ms >= $3 AND bar_ms < $4
             ORDER BY bar_ms",
        )?;
        Ok(Self {
            tx,
            info,
            underlying: underlying.to_owned(),
            session,
            contracts,
            bars,
            index_bars,
        })
    }

    /// The release every read of this reader uses.
    pub fn release(&self) -> &ReleaseInfo {
        &self.info
    }

    /// The usable session-expiries with a session in `from ..= to`, in order.
    pub fn sessions(
        &mut self,
        (from, to): (NaiveDate, NaiveDate),
    ) -> Result<Vec<OptionSessionRef>> {
        Ok(self
            .tx
            .query(
                "SELECT session, expiry FROM research_history.option_sessions
                 WHERE release_id = $1 AND underlying = $2 AND usable
                   AND session BETWEEN $3 AND $4
                 ORDER BY session, expiry",
                &[&self.info.release_id, &self.underlying, &from, &to],
            )?
            .into_iter()
            .map(|row| OptionSessionRef {
                session: row.get(0),
                expiry: row.get(1),
            })
            .collect())
    }

    /// Read one usable session of one expiry. A session the release marked
    /// unusable, or one it does not hold, is refused.
    pub fn read(&mut self, session: OptionSessionRef) -> Result<OptionSessionData> {
        let (start, end) = session_bounds(session.session)?;
        let release_id = self.info.release_id;
        let underlying = self.underlying.as_str();
        let row = self
            .tx
            .query_opt(
                &self.session,
                &[&release_id, &underlying, &session.session, &session.expiry],
            )?
            .ok_or("research_history_option_session_missing")?;
        if !row.get::<_, bool>(0) {
            return Err("research_history_option_session_unusable".into());
        }
        let lot_size: i32 = row
            .get::<_, Option<i32>>(1)
            .ok_or("research_history_option_lot_missing")?;
        let mut contracts = Vec::new();
        let mut index = BTreeMap::new();
        for row in self.tx.query(
            &self.contracts,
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
        let mut bars = self
            .tx
            .query(&self.bars, &[&release_id, &ids, &start, &end])?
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
        let index_bars = self
            .tx
            .query(&self.index_bars, &[&release_id, &underlying, &start, &end])?
            .into_iter()
            .map(|row| HistoryIndexBar {
                bar_ms: row.get(0),
                open: i64::from(row.get::<_, i32>(1)),
                high: i64::from(row.get::<_, i32>(2)),
                low: i64::from(row.get::<_, i32>(3)),
                close: i64::from(row.get::<_, i32>(4)),
            })
            .collect();
        Ok(OptionSessionData {
            release: self.info.clone(),
            underlying: self.underlying.clone(),
            session,
            lot_size: u32::try_from(lot_size).map_err(|_| "research_history_option_lot_invalid")?,
            contracts,
            bars,
            index_bars,
        })
    }

    /// End the snapshot and return the release it read.
    pub fn finish(self) -> Result<ReleaseInfo> {
        self.tx.commit()?;
        Ok(self.info)
    }
}
