//! The frames of a bar worker. Both ends are the same build, so there is no
//! version.

use super::super::wire::{Decoded, INVALID, MAX_ERROR_MESSAGE, Reader, frame, put_len, put_text};
use super::{
    BarDetail, BarExecution, BarMarket, BarPosition, BarSplit, BarWorkerBatch, BarWorkerFailure,
    BarWorkerInit, BarWorkerReply,
};

const MAX_CODE: usize = 64;
const TARGET_BYTES: usize = 12;

fn put_column(out: &mut Vec<u8>, values: &[i64]) {
    for value in values {
        out.extend(value.to_le_bytes());
    }
}

impl BarWorkerInit {
    pub fn encode(&self, out: &mut Vec<u8>) {
        frame(out, |out| {
            put_text(out, &self.source);
            put_text(out, &self.params_json);
            out.extend(self.memory_limit.to_le_bytes());
            out.extend(self.wall_ms.to_le_bytes());
        });
    }

    pub(super) fn decode(body: &[u8]) -> Decoded<Self> {
        let mut input = Reader(body);
        let init = Self {
            source: input.text()?.into(),
            params_json: input.text()?.into(),
            memory_limit: input.u64()?,
            wall_ms: input.u64()?,
        };
        input.end()?;
        Ok(init)
    }
}

impl BarWorkerBatch {
    pub fn encode(&self, out: &mut Vec<u8>) {
        frame(out, |out| {
            out.extend(self.at_ms.to_le_bytes());
            out.push(u8::from(self.split == BarSplit::Test));
            put_len(out, self.ids.len());
            put_column(out, &self.ids);
            put_column(out, &self.close_paise);
            out.push(u8::from(self.detail.is_some()));
            if let Some(detail) = &self.detail {
                for column in detail.columns() {
                    put_column(out, column);
                }
            }
            out.push(u8::from(self.execution.is_some()));
            if let Some(execution) = &self.execution {
                out.push(u8::from(execution.reset));
                out.extend(execution.cash_paise.to_le_bytes());
                put_len(out, execution.positions.len());
                for position in &execution.positions {
                    out.extend(position.id.to_le_bytes());
                    out.extend(position.units.to_le_bytes());
                    out.extend(position.entry_paise.to_le_bytes());
                }
            }
            out.push(u8::from(self.market.is_some()));
            if let Some(m) = &self.market {
                out.extend(m.equal_weight_ret_bps.to_le_bytes());
                out.extend(m.market_vol_20d_bps.to_le_bytes());
                out.extend(m.breadth_above_20ma_bps.to_le_bytes());
                out.extend(m.breadth_above_50ma_bps.to_le_bytes());
                out.extend(m.advancers.to_le_bytes());
                out.extend(m.decliners.to_le_bytes());
                out.extend(m.total.to_le_bytes());
            }
        });
    }

    pub(super) fn decode(body: &[u8]) -> Decoded<Self> {
        let mut input = Reader(body);
        let at_ms = input.i64()?;
        let split = if input.flag()? {
            BarSplit::Test
        } else {
            BarSplit::Training
        };
        let len = input.len()?;
        let ids = input.column(len)?;
        let close_paise = input.column(len)?;
        let detail = if input.flag()? {
            Some(BarDetail {
                open_paise: input.column(len)?,
                high_paise: input.column(len)?,
                low_paise: input.column(len)?,
                volume: input.column(len)?,
            })
        } else {
            None
        };
        let execution = if input.flag()? {
            Some(BarExecution {
                reset: input.flag()?,
                cash_paise: input.i64()?,
                positions: (0..input.len()?)
                    .map(|_| {
                        Ok(BarPosition {
                            id: input.i64()?,
                            units: input.u64()?,
                            entry_paise: input.i64()?,
                        })
                    })
                    .collect::<Decoded<_>>()?,
            })
        } else {
            None
        };
        let market = if input.flag()? {
            Some(BarMarket {
                equal_weight_ret_bps: input.i64()?,
                market_vol_20d_bps: input.i64()?,
                breadth_above_20ma_bps: input.i64()?,
                breadth_above_50ma_bps: input.i64()?,
                advancers: input.u64()?,
                decliners: input.u64()?,
                total: input.u64()?,
            })
        } else {
            None
        };
        input.end()?;
        Ok(Self {
            at_ms,
            split,
            ids,
            close_paise,
            detail,
            execution,
            market,
        })
    }
}

/// The longest reply body a worker may send for a batch of `rows` bars.
pub fn max_reply_bytes(rows: usize) -> usize {
    (1 + 4 + rows * TARGET_BYTES).max(1 + 4 + MAX_CODE + 4 + MAX_ERROR_MESSAGE)
}

pub(super) fn encode_reply(reply: &BarWorkerReply, out: &mut Vec<u8>) {
    frame(out, |out| match reply {
        Ok(targets) => {
            out.push(1);
            put_len(out, targets.len());
            for (row, units) in targets {
                put_len(out, *row);
                out.extend(units.to_le_bytes());
            }
        }
        Err(failure) => {
            out.push(0);
            put_text(out, &failure.code);
            let end = failure.message.floor_char_boundary(MAX_ERROR_MESSAGE);
            put_text(out, &failure.message[..end]);
        }
    });
}

/// Read a reply body. The worker ran untrusted code, so the caller must still
/// check each row and unit count against its batch.
pub fn decode_reply(body: &[u8]) -> Result<BarWorkerReply, &'static str> {
    let mut input = Reader(body);
    let reply = if input.flag()? {
        let len = input.len()?;
        if len.checked_mul(TARGET_BYTES) != Some(input.0.len()) {
            return Err(INVALID);
        }
        Ok((0..len)
            .map(|_| Ok((input.len()?, input.u64()?)))
            .collect::<Decoded<_>>()?)
    } else {
        let failure = BarWorkerFailure {
            code: input.text()?.into(),
            message: input.text()?.into(),
        };
        let named = |b: u8| b.is_ascii_lowercase() || b == b'_';
        if failure.code.len() > MAX_CODE || !failure.code.bytes().all(named) {
            return Err(INVALID);
        }
        Err(failure)
    };
    input.end()?;
    Ok(reply)
}
