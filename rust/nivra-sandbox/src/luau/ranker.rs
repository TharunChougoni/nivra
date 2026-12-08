//! Ranker scripts: the `ranker_luau_v1` contract.
//!
//! [`RankerVm`] calls a script's `score(snapshot)` with a frozen snapshot of
//! instrument feature rows and returns finite scores for a subset of those
//! instruments. `nivra strategy-check` runs it in process.

use super::{
    LuauError, LuauErrorCode, LuauLimits, LuauVm, RANKER_MEMORY_LIMIT, check_finite_f64,
    params_table, strict_metatable,
};
use mlua::{Function, Lua, Table, Value};
use std::{collections::BTreeMap, time::Duration};

pub const RANKER_ABI: &str = "ranker_luau_v1";
pub const RANKER_ENTRYPOINT: &str = "score";
pub const RANKER_TICK_LIMIT: u64 = 10_000_000;
pub const MAX_RANKER_KEYS: usize = 4096;

const MAX_KEY_BYTES: usize = 512;
const MAX_FEATURE_NAME_BYTES: usize = 128;
const MAX_FEATURES_PER_ROW: usize = 256;

#[derive(Clone, Debug, PartialEq)]
pub struct RankerRow {
    pub key: String,
    pub features: BTreeMap<String, f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RankerSnapshot {
    pub rows: Vec<RankerRow>,
}

pub struct RankerVm {
    vm: LuauVm,
    score: Function,
    params: Table,
    strict: Table,
}

impl RankerVm {
    pub fn load(
        source: &str,
        params_json: &str,
        wall_deadline: Duration,
    ) -> Result<Self, LuauError> {
        if wall_deadline.is_zero() {
            return Err(LuauError::new(
                LuauErrorCode::LimitsInvalid,
                "wall_deadline must be positive",
            ));
        }
        let vm = LuauVm::new(&LuauLimits {
            memory_limit_bytes: RANKER_MEMORY_LIMIT,
            max_interrupt_ticks: RANKER_TICK_LIMIT,
            wall_deadline: Some(wall_deadline),
            ..LuauLimits::default()
        })?;
        let params = params_table(&vm, params_json)?;
        vm.load(source)?;
        vm.require(RANKER_ENTRYPOINT)?;
        let (score, strict) = vm.run(|lua| {
            Ok((
                lua.globals().get(RANKER_ENTRYPOINT)?,
                strict_metatable(lua)?,
            ))
        })?;
        Ok(Self {
            vm,
            score,
            params,
            strict,
        })
    }

    pub fn score(&mut self, snapshot: &RankerSnapshot) -> Result<BTreeMap<String, f64>, LuauError> {
        let ordered = validate_snapshot(snapshot)?;
        self.vm
            .run(|lua| {
                let input = build_snapshot(lua, &self.strict, &self.params, &ordered)?;
                let returned = self.score.call::<Value>(input)?;
                read_scores(&returned, &ordered)
            })?
            .map_err(|message| LuauError::new(LuauErrorCode::OutputInvalid, message))
    }
}

fn validate_snapshot<'a>(snapshot: &'a RankerSnapshot) -> Result<Vec<&'a RankerRow>, LuauError> {
    if snapshot.rows.len() > MAX_RANKER_KEYS {
        return Err(LuauError::new(
            LuauErrorCode::InputInvalid,
            format!("more than {MAX_RANKER_KEYS} rows"),
        ));
    }
    let mut ordered: Vec<&'a RankerRow> = snapshot.rows.iter().collect();
    ordered.sort_by(|a, b| a.key.cmp(&b.key));
    for row in &ordered {
        if row.key.is_empty() || row.key.len() > MAX_KEY_BYTES {
            return Err(LuauError::new(
                LuauErrorCode::InputInvalid,
                "row key is empty or too long",
            ));
        }
        if row.features.len() > MAX_FEATURES_PER_ROW {
            return Err(LuauError::new(
                LuauErrorCode::InputInvalid,
                format!("more than {MAX_FEATURES_PER_ROW} features in row"),
            ));
        }
        if row
            .features
            .keys()
            .any(|name| name.is_empty() || name.len() > MAX_FEATURE_NAME_BYTES)
        {
            return Err(LuauError::new(
                LuauErrorCode::InputInvalid,
                "feature name is empty or too long",
            ));
        }
    }
    if ordered.windows(2).any(|pair| pair[0].key == pair[1].key) {
        return Err(LuauError::new(
            LuauErrorCode::InputInvalid,
            "duplicate instrument key in snapshot",
        ));
    }
    Ok(ordered)
}

fn build_snapshot(
    lua: &Lua,
    strict: &Table,
    params: &Table,
    ordered: &[&RankerRow],
) -> mlua::Result<Table> {
    let rows_table = lua.create_table_with_capacity(ordered.len(), 0)?;
    let features_map = lua.create_table_with_capacity(0, ordered.len())?;
    for (index, row) in ordered.iter().enumerate() {
        let feat_table = lua.create_table_with_capacity(0, row.features.len())?;
        for (name, value) in &row.features {
            if value.is_finite() {
                feat_table.raw_set(name.as_str(), *value)?;
            }
        }
        // Read-only with no strict metatable so missing features read `nil`.
        feat_table.set_readonly(true);

        let key = lua.create_string(&row.key)?;
        let row_record = lua.create_table_with_capacity(0, 2)?;
        row_record.raw_set("key", key.clone())?;
        row_record.raw_set("features", feat_table.clone())?;
        row_record.set_metatable(Some(strict.clone()))?;
        row_record.set_readonly(true);

        rows_table.raw_set(index + 1, row_record)?;
        features_map.raw_set(key, feat_table)?;
    }
    rows_table.set_readonly(true);
    // Read-only with no strict metatable so missing instrument keys read `nil`.
    features_map.set_readonly(true);

    let snapshot = lua.create_table_with_capacity(0, 4)?;
    snapshot.raw_set("abi", lua.create_string(RANKER_ABI)?)?;
    snapshot.raw_set("rows", rows_table)?;
    snapshot.raw_set("features", features_map)?;
    snapshot.raw_set("params", params.clone())?;
    snapshot.set_metatable(Some(strict.clone()))?;
    snapshot.set_readonly(true);
    Ok(snapshot)
}

fn read_scores(
    returned: &Value,
    ordered: &[&RankerRow],
) -> mlua::Result<Result<BTreeMap<String, f64>, String>> {
    let Value::Table(table) = returned else {
        return Ok(Err(format!(
            "{RANKER_ENTRYPOINT} must return a table of scores, got {}",
            returned.type_name()
        )));
    };
    let mut scores = BTreeMap::new();
    for entry in table.pairs::<Value, Value>() {
        let (key_val, score_val) = entry?;
        if scores.len() >= MAX_RANKER_KEYS {
            return Ok(Err(format!("more than {MAX_RANKER_KEYS} scores")));
        }
        let key = match key_val {
            Value::String(text) => match text.to_str() {
                Ok(s) => s.to_owned(),
                Err(_) => return Ok(Err("score key must be UTF-8".into())),
            },
            other => {
                return Ok(Err(format!(
                    "score key must be a string, got {}",
                    other.type_name()
                )));
            }
        };
        if key.is_empty() {
            return Ok(Err("score key must not be empty".into()));
        }
        if ordered
            .binary_search_by(|row| row.key.as_str().cmp(key.as_str()))
            .is_err()
        {
            return Ok(Err(format!("{key} is not in snapshot.rows")));
        }
        let score = match score_val {
            Value::Number(v) => v,
            Value::Integer(v) => v as f64,
            other => {
                return Ok(Err(format!(
                    "score for {key} must be a number, got {}",
                    other.type_name()
                )));
            }
        };
        if let Err(message) = check_finite_f64(score, &key) {
            return Ok(Err(message));
        }
        scores.insert(key, score);
    }
    Ok(Ok(scores))
}

#[cfg(test)]
mod tests;
