//! Re-encode an observation's JSON as a pickle (protocol 2) the runner loads
//! about four times faster than JSON. Only dict, list, str, int, float, bool
//! and None opcodes appear, in document order, so the strategy receives the
//! same objects `json.loads` would build: Rust's float parse and Python's
//! are both correctly rounded.
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use std::fmt;

/// The pickle of one JSON document, or `strategy_input_limit` when it is
/// not one or holds an integer outside `i64`/`u64`.
pub(super) fn from_json(json: &[u8]) -> Result<Vec<u8>, &'static str> {
    let mut out = Vec::with_capacity(json.len());
    out.extend_from_slice(b"\x80\x02");
    let mut source = serde_json::Deserializer::from_slice(json);
    Pickle(&mut out)
        .deserialize(&mut source)
        .and_then(|()| source.end())
        .map_err(|_| "strategy_input_limit")?;
    out.push(b'.');
    Ok(out)
}

struct Pickle<'a>(&'a mut Vec<u8>);

impl Pickle<'_> {
    fn int(self, value: i128) {
        if let Ok(small) = i32::try_from(value) {
            self.0.push(b'J');
            self.0.extend_from_slice(&small.to_le_bytes());
            return;
        }
        // LONG1: little-endian two's complement in the fewest bytes.
        let bytes = value.to_le_bytes();
        let mut len = bytes.len();
        while len > 1 {
            let (last, next) = (bytes[len - 1], bytes[len - 2]);
            if (last == 0 && next < 0x80) || (last == 0xff && next >= 0x80) {
                len -= 1;
            } else {
                break;
            }
        }
        self.0.extend_from_slice(&[0x8a, len as u8]);
        self.0.extend_from_slice(&bytes[..len]);
    }
}

impl<'de> DeserializeSeed<'de> for Pickle<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Pickle<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        self.0.push(b'N');
        Ok(())
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<(), E> {
        self.0.push(if value { 0x88 } else { 0x89 });
        Ok(())
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<(), E> {
        self.int(value.into());
        Ok(())
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<(), E> {
        self.int(value.into());
        Ok(())
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<(), E> {
        self.0.push(b'G');
        self.0.extend_from_slice(&value.to_be_bytes());
        Ok(())
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<(), E> {
        let len = u32::try_from(value.len()).map_err(|_| E::custom("string too long"))?;
        self.0.push(b'X');
        self.0.extend_from_slice(&len.to_le_bytes());
        self.0.extend_from_slice(value.as_bytes());
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<(), A::Error> {
        self.0.extend_from_slice(b"](");
        while items.next_element_seed(Pickle(&mut *self.0))?.is_some() {}
        self.0.push(b'e');
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<(), A::Error> {
        self.0.extend_from_slice(b"}(");
        while entries.next_key_seed(Pickle(&mut *self.0))?.is_some() {
            entries.next_value_seed(Pickle(&mut *self.0))?;
        }
        self.0.push(b'u');
        Ok(())
    }
}
