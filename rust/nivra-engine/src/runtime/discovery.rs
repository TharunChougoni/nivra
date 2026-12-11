//! Frozen scanner evidence for Luna. Screening observations never authorize fills.
use super::*;
use nivra_core::execution::{Instrument, Scanner};
use serde_json::{Value, json};

mod projection;
mod settings;
pub(crate) use projection::*;
pub(crate) use settings::*;

pub(crate) fn snapshot(
    c: &Config,
    instruments: &[Instrument],
    settings: &Settings,
    now: i64,
) -> Result<Value> {
    let scan = wide::read_scanner(&c.directory)?.unwrap_or_default();
    Ok(project(&scan, instruments, settings, now))
}

/// The same upper median used by scanner triggers (#20).
pub(crate) fn median(mut values: Vec<f64>) -> f64 {
    values.retain(|v| v.is_finite());
    values.sort_by(f64::total_cmp);
    values.get(values.len() / 2).copied().unwrap_or(0.0)
}
