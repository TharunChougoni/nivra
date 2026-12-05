//! Read-only daily-bar research.
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const MAX_RANKED_ROWS: usize = 20;

#[derive(Serialize)]
pub struct Summary {
    pub instruments: usize,
    pub bars: usize,
    pub first_day: NaiveDate,
    pub last_day: NaiveDate,
    pub ranked_close_returns: Vec<serde_json::Value>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveDataset {
    pub schema: u8,
    pub bars: Vec<ArchiveBar>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveBar {
    pub key: String,
    pub day: NaiveDate,
    pub close_paise: i64,
}

pub fn evaluate_archive(dataset: &ArchiveDataset) -> Result<Summary, &'static str> {
    if dataset.schema != 2 || dataset.bars.is_empty() {
        return Err("daily_dataset_invalid");
    }
    let mut series = BTreeMap::<String, BTreeMap<NaiveDate, f64>>::new();
    for bar in &dataset.bars {
        if bar.key.is_empty() || bar.key.len() > 128 || bar.close_paise <= 0 {
            return Err("daily_row");
        }
        if series
            .entry(bar.key.clone())
            .or_default()
            .insert(bar.day, bar.close_paise as f64)
            .is_some()
        {
            return Err("daily_conflict");
        }
    }
    summarize(&series)
}

fn summarize(series: &BTreeMap<String, BTreeMap<NaiveDate, f64>>) -> Result<Summary, &'static str> {
    let mut ranked = vec![];
    let mut first = None;
    let mut last = None;
    let mut count = 0;
    for (key, bars) in series {
        let (Some((start, a)), Some((end, b))) = (bars.first_key_value(), bars.last_key_value())
        else {
            continue;
        };
        first = Some(first.map_or(*start, |d: NaiveDate| d.min(*start)));
        last = Some(last.map_or(*end, |d: NaiveDate| d.max(*end)));
        count += bars.len();
        let ret = b / a - 1.0;
        if !ret.is_finite() {
            return Err("daily_return");
        }
        ranked.push(serde_json::json!({"instrument_key":key,"bars":bars.len(),"first_day":start,"last_day":end,"unadjusted_close_return":ret}));
    }
    ranked.sort_by(|a, b| {
        b["unadjusted_close_return"]
            .as_f64()
            .partial_cmp(&a["unadjusted_close_return"].as_f64())
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                a["instrument_key"]
                    .as_str()
                    .cmp(&b["instrument_key"].as_str())
            })
    });
    ranked.truncate(MAX_RANKED_ROWS);
    Ok(Summary {
        instruments: series.len(),
        bars: count,
        first_day: first.ok_or("daily_empty")?,
        last_day: last.ok_or("daily_empty")?,
        ranked_close_returns: ranked,
    })
}
