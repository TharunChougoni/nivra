//! Canonical JSON for content-addressed reports and strategy artifacts:
//! object keys sorted recursively, arrays in order, finite numbers (with
//! `-0.0` normalized to `0`), compact output. Money is serialized as an exact
//! decimal string (`Amount`), while strategy parameters may carry finite
//! floats (Luau numbers). A reader can recompute a claimed SHA-256 from the
//! embedded JSON without knowing Rust field order.
use nivra_core::replay::digest;
use serde::Serialize;
use serde_json::{Number, Value};

pub fn bytes<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, String> {
    let mut value =
        serde_json::to_value(value).map_err(|_| "canonical_json_invalid".to_string())?;
    value.sort_all_objects();
    normalize_numbers(&mut value)?;
    serde_json::to_vec(&value).map_err(|_| "canonical_json_invalid".to_string())
}

pub fn sha256<T: Serialize + ?Sized>(value: &T) -> Result<String, String> {
    Ok(digest(&bytes(value)?))
}

fn normalize_numbers(value: &mut Value) -> Result<(), String> {
    match value {
        Value::Number(number) => {
            if !number.is_i64() && !number.is_u64() {
                let Some(f) = number.as_f64().filter(|f| f.is_finite()) else {
                    return Err("canonical_json_float_unsupported".into());
                };
                if f == 0.0 {
                    *number = Number::from(0);
                }
            }
            Ok(())
        }
        Value::Object(object) => object.values_mut().try_for_each(normalize_numbers),
        Value::Array(array) => array.iter_mut().try_for_each(normalize_numbers),
        _ => Ok(()),
    }
}
