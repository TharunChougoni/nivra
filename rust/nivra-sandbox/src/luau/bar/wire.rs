//! Frames between a bar worker and its launcher: a little-endian `u32` length,
//! then that many bytes. Integers are little-endian and text is UTF-8 behind
//! its `u32` length. Both ends are the same build, so there is no version.

use super::{
    BarDetail, BarExecution, BarPosition, BarSplit, BarWorkerBatch, BarWorkerFailure,
    BarWorkerInit, BarWorkerReply,
};
use std::io::{ErrorKind, Read};

/// More than any batch the archive can produce.
const MAX_FRAME: usize = 32 * 1024 * 1024;
const MAX_CODE: usize = 64;
const MAX_MESSAGE: usize = 8 * 1024;
const TARGET_BYTES: usize = 12;

const INVALID: &str = "bar_worker_frame_invalid";

type Decoded<T> = Result<T, &'static str>;

/// Append one frame whose body `body` writes.
fn frame(out: &mut Vec<u8>, body: impl FnOnce(&mut Vec<u8>)) {
    let start = out.len();
    out.extend([0; 4]);
    body(out);
    let len = u32::try_from(out.len() - start - 4).unwrap_or(u32::MAX);
    out[start..start + 4].copy_from_slice(&len.to_le_bytes());
}

/// `false` when the input ended before a frame began.
pub(super) fn read_frame(input: &mut impl Read, body: &mut Vec<u8>) -> Result<bool, String> {
    let mut len = [0; 4];
    let mut read = 0;
    while read < len.len() {
        match input.read(&mut len[read..]) {
            Ok(0) if read == 0 => return Ok(false),
            Ok(0) => return Err("bar_worker_input_truncated".into()),
            Ok(n) => read += n,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => return Err("bar_worker_input_unreadable".into()),
        }
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(INVALID.into());
    }
    body.resize(len, 0);
    input
        .read_exact(body)
        .map_err(|_| "bar_worker_input_truncated")?;
    Ok(true)
}

fn put_len(out: &mut Vec<u8>, len: usize) {
    out.extend(u32::try_from(len).unwrap_or(u32::MAX).to_le_bytes());
}

fn put_text(out: &mut Vec<u8>, text: &str) {
    put_len(out, text.len());
    out.extend(text.as_bytes());
}

fn put_column(out: &mut Vec<u8>, values: &[i64]) {
    for value in values {
        out.extend(value.to_le_bytes());
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Decoded<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(len).ok_or(INVALID)?;
        self.0 = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Decoded<[u8; N]> {
        self.take(N)?.try_into().map_err(|_| INVALID)
    }

    fn flag(&mut self) -> Decoded<bool> {
        match self.array()? {
            [0] => Ok(false),
            [1] => Ok(true),
            _ => Err(INVALID),
        }
    }

    fn len(&mut self) -> Decoded<usize> {
        Ok(u32::from_le_bytes(self.array()?) as usize)
    }

    fn u64(&mut self) -> Decoded<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn i64(&mut self) -> Decoded<i64> {
        Ok(i64::from_le_bytes(self.array()?))
    }

    fn text(&mut self) -> Decoded<String> {
        let len = self.len()?;
        String::from_utf8(self.take(len)?.to_vec()).map_err(|_| INVALID)
    }

    /// `len` values, whose bytes must exist before anything is allocated.
    fn column(&mut self, len: usize) -> Decoded<Vec<i64>> {
        let bytes = self.take(len.checked_mul(8).ok_or(INVALID)?)?;
        let (values, _) = bytes.as_chunks();
        Ok(values.iter().map(|v| i64::from_le_bytes(*v)).collect())
    }

    fn end(&self) -> Decoded<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(INVALID)
        }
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
            source: input.text()?,
            params_json: input.text()?,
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
        input.end()?;
        Ok(Self {
            at_ms,
            split,
            ids,
            close_paise,
            detail,
            execution,
        })
    }
}

/// The longest reply body a worker may send for a batch of `rows` bars.
pub fn max_reply_bytes(rows: usize) -> usize {
    (1 + 4 + rows * TARGET_BYTES).max(1 + 4 + MAX_CODE + 4 + MAX_MESSAGE)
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
            let end = failure.message.floor_char_boundary(MAX_MESSAGE);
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
            code: input.text()?,
            message: input.text()?,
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
