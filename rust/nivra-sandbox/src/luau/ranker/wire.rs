//! The frames of a ranker worker. Both ends are the same build, so there is no
//! version.

use super::super::wire::{Decoded, INVALID, Reader, frame, put_len, put_text};
use super::{
    MAX_FEATURE_NAME_BYTES, MAX_FEATURES_PER_ROW, MAX_KEY_BYTES, MAX_RANKER_KEYS, RankerRow,
    RankerSnapshot, RankerWorkerInit, RankerWorkerReply,
};
use crate::luau::{LuauError, LuauErrorCode};
use std::collections::BTreeMap;

const MAX_CODE: usize = 64;
const MAX_MESSAGE: usize = 8 * 1024;
const SCORE_ENTRY_MAX_BYTES: usize = 4 + MAX_KEY_BYTES + 8;

fn put_error(out: &mut Vec<u8>, error: &LuauError) {
    put_text(out, error.code.as_str());
    put_len(out, error.line.unwrap_or(0) as usize);
    let end = error.message.floor_char_boundary(MAX_MESSAGE);
    put_text(out, &error.message[..end]);
}

fn read_error(input: &mut Reader<'_>) -> Decoded<LuauError> {
    let code = LuauErrorCode::parse(input.text()?).ok_or(INVALID)?;
    let line = u32::try_from(input.len()?).map_err(|_| INVALID)?;
    let message = input.text()?;
    if message.len() > MAX_MESSAGE {
        return Err(INVALID);
    }
    Ok(LuauError {
        code,
        line: (line > 0).then_some(line),
        message: message.into(),
    })
}

impl RankerWorkerInit {
    pub fn encode(&self, out: &mut Vec<u8>) {
        frame(out, |out| {
            put_text(out, &self.source);
            put_text(out, &self.params_json);
            out.extend(self.wall_ms.to_le_bytes());
        });
    }

    pub(super) fn decode(body: &[u8]) -> Decoded<Self> {
        let mut input = Reader(body);
        let init = Self {
            source: input.text()?.into(),
            params_json: input.text()?.into(),
            wall_ms: input.u64()?,
        };
        input.end()?;
        Ok(init)
    }
}

impl RankerSnapshot {
    pub fn encode(&self, out: &mut Vec<u8>) {
        frame(out, |out| {
            put_len(out, self.rows.len());
            for row in &self.rows {
                put_text(out, &row.key);
                put_len(out, row.features.len());
                for (name, value) in &row.features {
                    put_text(out, name);
                    out.extend(value.to_le_bytes());
                }
            }
        });
    }

    pub(super) fn decode(body: &[u8]) -> Decoded<Self> {
        let mut input = Reader(body);
        let row_count = input.len()?;
        if row_count > MAX_RANKER_KEYS {
            return Err(INVALID);
        }
        let mut rows = Vec::new();
        for _ in 0..row_count {
            let key = input.text()?;
            if key.is_empty() || key.len() > MAX_KEY_BYTES {
                return Err(INVALID);
            }
            let feat_count = input.len()?;
            if feat_count > MAX_FEATURES_PER_ROW {
                return Err(INVALID);
            }
            let mut features = BTreeMap::new();
            for _ in 0..feat_count {
                let name = input.text()?;
                if name.is_empty() || name.len() > MAX_FEATURE_NAME_BYTES {
                    return Err(INVALID);
                }
                let value = input.f64()?;
                if features.insert(name.to_owned(), value).is_some() {
                    return Err(INVALID);
                }
            }
            rows.push(RankerRow {
                key: key.to_owned(),
                features,
            });
        }
        input.end()?;
        Ok(Self { rows })
    }
}

/// The longest ready body a worker may send.
pub fn max_ready_bytes() -> usize {
    1 + 4 + MAX_CODE + 4 + 4 + MAX_MESSAGE
}

/// The longest reply body a worker may send for a snapshot of `rows` rows.
pub fn max_reply_bytes(rows: usize) -> usize {
    let ok_bound = 1 + 4 + rows.min(MAX_RANKER_KEYS) * SCORE_ENTRY_MAX_BYTES;
    ok_bound.max(max_ready_bytes())
}

pub(super) fn encode_ready(ready: Result<(), &LuauError>, out: &mut Vec<u8>) {
    frame(out, |out| match ready {
        Ok(()) => out.push(1),
        Err(error) => {
            out.push(0);
            put_error(out, error);
        }
    });
}

pub fn decode_ready(body: &[u8]) -> Decoded<Result<(), LuauError>> {
    let mut input = Reader(body);
    let outcome = if input.flag()? {
        Ok(())
    } else {
        Err(read_error(&mut input)?)
    };
    input.end()?;
    Ok(outcome)
}

pub(super) fn encode_reply(reply: &RankerWorkerReply, out: &mut Vec<u8>) {
    frame(out, |out| match reply {
        Ok(scores) => {
            out.push(1);
            put_len(out, scores.len());
            for (key, score) in scores {
                put_text(out, key);
                out.extend(score.to_le_bytes());
            }
        }
        Err(error) => {
            out.push(0);
            put_error(out, error);
        }
    });
}

/// Read a reply body. The worker ran untrusted code, so the caller must still
/// check each key against its snapshot.
pub fn decode_reply(body: &[u8]) -> Decoded<RankerWorkerReply> {
    let mut input = Reader(body);
    let reply = if input.flag()? {
        let len = input.len()?;
        if len > MAX_RANKER_KEYS {
            return Err(INVALID);
        }
        let mut scores = BTreeMap::new();
        for _ in 0..len {
            let key = input.text()?;
            let score = input.f64()?;
            if key.is_empty()
                || key.len() > MAX_KEY_BYTES
                || !score.is_finite()
                || scores.insert(key.to_owned(), score).is_some()
            {
                return Err(INVALID);
            }
        }
        Ok(scores)
    } else {
        Err(read_error(&mut input)?)
    };
    input.end()?;
    Ok(reply)
}
