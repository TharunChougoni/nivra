//! Stream a replay read as binary `COPY`. Fetching a cursor built one `Row`
//! per bar and cost several times the query itself on a decade of bars.
use super::{BarUnit, Result};
use chrono::NaiveDate;
use postgres::Transaction;
use std::io::BufRead;

/// One replay row of `(day | bar_ms, instrument_id, o, h, l, c, volume)`.
pub(super) struct CopyRow {
    /// IST midnight of `day`, or `bar_ms`, in Unix milliseconds.
    pub at: i64,
    pub instrument_id: i32,
    pub ohlcv: [i64; 5],
}

const SIGNATURE: &[u8; 11] = b"PGCOPY\n\xff\r\n\0";
/// The signature, flags and header extension length.
const HEADER: usize = SIGNATURE.len() + 8;
const INVALID: &str = "archive_bars_copy_invalid";

/// Run `select` as `COPY ... (FORMAT binary)` and pass each row in order.
/// `select` must yield the columns of [`CopyRow`], with `day` a `date` for
/// [`BarUnit::Day`] and `bar_ms` a `bigint` for [`BarUnit::Minute`].
pub(super) fn copy_rows(
    tx: &mut Transaction<'_>,
    select: &str,
    unit: BarUnit,
    mut each: impl FnMut(CopyRow) -> Result<()>,
) -> Result<()> {
    let mut reader = tx.copy_out(&format!("COPY ({select}) TO STDOUT (FORMAT binary)"))?;
    let mut decoder = Decoder {
        unit,
        epoch: NaiveDate::from_ymd_opt(2000, 1, 1).ok_or(INVALID)?,
        last_day: None,
    };
    let mut pending = Vec::new();
    let mut started = false;
    let mut ended = false;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        pending.extend_from_slice(chunk);
        let read = chunk.len();
        reader.consume(read);
        let mut at = 0;
        if !started {
            match header(&pending)? {
                Some(start) => (at, started) = (start, true),
                None => continue,
            }
        }
        while !ended {
            match decoder.tuple(&pending[at..])? {
                Some((used, row)) => {
                    at += used;
                    match row {
                        Some(row) => each(row)?,
                        None => ended = true,
                    }
                }
                None => break,
            }
        }
        if ended && at != pending.len() {
            return Err(INVALID.into());
        }
        pending.drain(..at);
    }
    if !ended || !pending.is_empty() {
        return Err(INVALID.into());
    }
    Ok(())
}

/// Where the first tuple starts, once the whole header has arrived.
fn header(bytes: &[u8]) -> Result<Option<usize>> {
    if bytes.len() < HEADER {
        return Ok(None);
    }
    let flags = u32::from_be_bytes(be(bytes, SIGNATURE.len()).ok_or(INVALID)?);
    let extension = u32::from_be_bytes(be(bytes, SIGNATURE.len() + 4).ok_or(INVALID)?);
    // Bit 16 says each tuple carries an OID, which this reader never asks for.
    if &bytes[..SIGNATURE.len()] != SIGNATURE || flags & (1 << 16) != 0 {
        return Err(INVALID.into());
    }
    let start = HEADER + extension as usize;
    Ok((bytes.len() >= start).then_some(start))
}

fn be<const N: usize>(bytes: &[u8], at: usize) -> Option<[u8; N]> {
    bytes.get(at..at.checked_add(N)?)?.try_into().ok()
}

struct Decoder {
    unit: BarUnit,
    epoch: NaiveDate,
    /// The last `date` read and its IST midnight, since a day repeats for
    /// every instrument.
    last_day: Option<(i32, i64)>,
}

impl Decoder {
    /// The next tuple and its length, `Some((2, None))` for the trailer, or
    /// `None` until the whole tuple has arrived.
    fn tuple(&mut self, bytes: &[u8]) -> Result<Option<(usize, Option<CopyRow>)>> {
        let Some(count) = be::<2>(bytes, 0).map(i16::from_be_bytes) else {
            return Ok(None);
        };
        if count == -1 {
            return Ok(Some((2, None)));
        }
        if count != 7 {
            return Err(INVALID.into());
        }
        let mut at = 2;
        let mut field = |width: usize| -> Result<Option<&[u8]>> {
            let Some(len) = be::<4>(bytes, at).map(i32::from_be_bytes) else {
                return Ok(None);
            };
            if usize::try_from(len).ok() != Some(width) {
                return Err(INVALID.into());
            }
            let Some(value) = bytes.get(at + 4..at + 4 + width) else {
                return Ok(None);
            };
            at += 4 + width;
            Ok(Some(value))
        };
        let int8 = |value: &[u8]| i64::from_be_bytes(value.try_into().expect("8 bytes"));
        let time = match self.unit {
            BarUnit::Day => field(4)?,
            BarUnit::Minute => field(8)?,
        };
        let Some(time) = time else { return Ok(None) };
        let Some(instrument) = field(4)? else {
            return Ok(None);
        };
        let mut ohlcv = [0; 5];
        for value in &mut ohlcv {
            let Some(bytes) = field(8)? else {
                return Ok(None);
            };
            *value = int8(bytes);
        }
        let at_ms = match self.unit {
            BarUnit::Day => self.midnight(i32::from_be_bytes(time.try_into()?))?,
            BarUnit::Minute => int8(time),
        };
        Ok(Some((
            at,
            Some(CopyRow {
                at: at_ms,
                instrument_id: i32::from_be_bytes(instrument.try_into()?),
                ohlcv,
            }),
        )))
    }

    /// IST midnight of a `date` given as days since 2000-01-01.
    fn midnight(&mut self, days: i32) -> Result<i64> {
        if let Some((last, at)) = self.last_day
            && last == days
        {
            return Ok(at);
        }
        let day = self
            .epoch
            .checked_add_signed(chrono::TimeDelta::days(days.into()))
            .ok_or(INVALID)?;
        let at = nivra_core::time::ist_midnight_ms(day);
        self.last_day = Some((days, at));
        Ok(at)
    }
}
