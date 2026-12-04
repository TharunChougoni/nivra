//! Frames between a Luau worker and its launcher: a little-endian `u32` length,
//! then that many bytes. Integers are little-endian and text is UTF-8 behind
//! its `u32` length.

use std::io::{ErrorKind, Read};

/// More than any frame a launcher sends.
const MAX_FRAME: usize = 32 * 1024 * 1024;

pub(super) const INVALID: &str = "luau_worker_frame_invalid";

pub(super) type Decoded<T> = Result<T, &'static str>;

/// Append one frame whose body `body` writes.
pub(super) fn frame(out: &mut Vec<u8>, body: impl FnOnce(&mut Vec<u8>)) {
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
            Ok(0) => return Err("luau_worker_input_truncated".into()),
            Ok(n) => read += n,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => return Err("luau_worker_input_unreadable".into()),
        }
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(INVALID.into());
    }
    body.resize(len, 0);
    input
        .read_exact(body)
        .map_err(|_| "luau_worker_input_truncated")?;
    Ok(true)
}

pub(super) fn put_len(out: &mut Vec<u8>, len: usize) {
    out.extend(u32::try_from(len).unwrap_or(u32::MAX).to_le_bytes());
}

pub(super) fn put_text(out: &mut Vec<u8>, text: &str) {
    put_len(out, text.len());
    out.extend(text.as_bytes());
}

pub(super) struct Reader<'a>(pub(super) &'a [u8]);

impl<'a> Reader<'a> {
    pub(super) fn take(&mut self, len: usize) -> Decoded<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(len).ok_or(INVALID)?;
        self.0 = rest;
        Ok(head)
    }

    pub(super) fn array<const N: usize>(&mut self) -> Decoded<[u8; N]> {
        self.take(N)?.try_into().map_err(|_| INVALID)
    }

    pub(super) fn flag(&mut self) -> Decoded<bool> {
        match self.array()? {
            [0] => Ok(false),
            [1] => Ok(true),
            _ => Err(INVALID),
        }
    }

    pub(super) fn len(&mut self) -> Decoded<usize> {
        Ok(u32::from_le_bytes(self.array()?) as usize)
    }

    pub(super) fn u64(&mut self) -> Decoded<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    pub(super) fn i64(&mut self) -> Decoded<i64> {
        Ok(i64::from_le_bytes(self.array()?))
    }

    pub(super) fn f64(&mut self) -> Decoded<f64> {
        Ok(f64::from_le_bytes(self.array()?))
    }

    pub(super) fn text(&mut self) -> Decoded<&'a str> {
        let len = self.len()?;
        std::str::from_utf8(self.take(len)?).map_err(|_| INVALID)
    }

    /// `len` values, whose bytes must exist before anything is allocated.
    pub(super) fn column(&mut self, len: usize) -> Decoded<Vec<i64>> {
        let bytes = self.take(len.checked_mul(8).ok_or(INVALID)?)?;
        let (values, _) = bytes.as_chunks();
        Ok(values.iter().map(|v| i64::from_le_bytes(*v)).collect())
    }

    pub(super) fn end(&self) -> Decoded<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(INVALID)
        }
    }
}
