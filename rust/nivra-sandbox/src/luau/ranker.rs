//! Ranker scripts: the `ranker_luau_v1` contract.
//!
//! [`RankerVm`] calls a script's `score(snapshot)` with a frozen snapshot of
//! instrument feature rows and returns finite scores for a subset of those
//! instruments. [`run_ranker_worker_stdio`] serves one in a hardened process,
//! and [`score_luau_in_worker`] runs one snapshot in that process with a
//! wall-clock kill backstop.

mod wire;

use super::{
    LuauError, LuauErrorCode, LuauLimits, LuauVm, RANKER_MEMORY_LIMIT, check_finite_f64,
    params_table, strict_metatable, wire::read_frame,
};
use crate::{Failure, stream::Stream};
use mlua::{Function, Lua, Table, Value};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

pub use wire::{decode_ready, decode_reply, max_ready_bytes, max_reply_bytes};

pub const RANKER_ABI: &str = "ranker_luau_v1";
pub const RANKER_ENTRYPOINT: &str = "score";
pub const RANKER_TICK_LIMIT: u64 = 10_000_000;
pub const MAX_RANKER_KEYS: usize = 4096;

const MAX_KEY_BYTES: usize = 512;
const MAX_FEATURE_NAME_BYTES: usize = 128;
const MAX_FEATURES_PER_ROW: usize = 256;
const MAX_SOURCE_BYTES: usize = 256 * 1024;
/// Room for a full script heap, full rings, the binary and one frame.
const WORKER_ADDRESS_SPACE: u64 = 2 * RANKER_MEMORY_LIMIT as u64 + 256 * 1024 * 1024;
/// Time for process startup, pipe I/O and scheduling on top of the script's
/// own deadline, so a slow script reports its error before the launcher kills
/// the worker.
const REPLY_GRACE: Duration = Duration::from_millis(500);

/// One instrument's features in a ranker snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct RankerRow {
    pub key: String,
    pub features: BTreeMap<String, f64>,
}

/// The frozen input of one `score(snapshot)` call.
#[derive(Clone, Debug, PartialEq)]
pub struct RankerSnapshot {
    pub rows: Vec<RankerRow>,
}

/// What a ranker worker needs before its first snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RankerWorkerInit {
    pub source: String,
    pub params_json: String,
    pub wall_ms: u64,
}

/// Scores by instrument key, or why the script failed.
pub type RankerWorkerReply = Result<BTreeMap<String, f64>, LuauError>;

/// One ranker script's VM.
pub struct RankerVm {
    vm: LuauVm,
    score: Function,
    params: Table,
    strict: Table,
}

impl RankerVm {
    /// Compile a ranker script, parse its params and check its `score`
    /// entrypoint.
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

    /// Call `score(snapshot)` and validate the returned score map.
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

fn from_features(
    features: &BTreeMap<String, serde_json::Value>,
) -> Result<(RankerSnapshot, String), Failure> {
    let mut params_json = "{}".to_owned();
    let mut rows = Vec::with_capacity(features.len());
    for (key, value) in features {
        if key == "params" {
            if !value.is_object() {
                return Err(Failure::Input);
            }
            params_json = value.to_string();
            continue;
        }
        if key.is_empty() || key.len() > MAX_KEY_BYTES || rows.len() >= MAX_RANKER_KEYS {
            return Err(Failure::Input);
        }
        let Some(object) = value.as_object() else {
            return Err(Failure::Input);
        };
        if object.len() > MAX_FEATURES_PER_ROW {
            return Err(Failure::Input);
        }
        let mut row_features = BTreeMap::new();
        for (name, val) in object {
            if name.is_empty() || name.len() > MAX_FEATURE_NAME_BYTES {
                return Err(Failure::Input);
            }
            match val {
                serde_json::Value::Null => {}
                serde_json::Value::Number(n) => {
                    let Some(f) = n.as_f64().filter(|f| f.is_finite()) else {
                        return Err(Failure::Input);
                    };
                    row_features.insert(name.clone(), f);
                }
                _ => return Err(Failure::Input),
            }
        }
        rows.push(RankerRow {
            key: key.clone(),
            features: row_features,
        });
    }
    Ok((RankerSnapshot { rows }, params_json))
}

fn map_luau_error(code: LuauErrorCode) -> Failure {
    match code {
        LuauErrorCode::LimitsInvalid => Failure::Config,
        LuauErrorCode::SourceTooLarge | LuauErrorCode::InputInvalid => Failure::Input,
        LuauErrorCode::WallDeadline | LuauErrorCode::InstructionLimit => Failure::WallTimeout,
        LuauErrorCode::OutputInvalid => Failure::OutputInvalid,
        LuauErrorCode::Syntax
        | LuauErrorCode::EntrypointMissing
        | LuauErrorCode::MemoryLimit
        | LuauErrorCode::Runtime => Failure::Exit,
    }
}

/// Serve one ranker over stdin and stdout until stdin closes or the script
/// fails. Call it first in a process of its own: it takes away the process's
/// files, network and children before it reads anything.
pub fn run_ranker_worker_stdio() -> Result<(), String> {
    crate::hardening::apply_worker_hardening(WORKER_ADDRESS_SPACE)
        .map_err(|error| format!("ranker_worker_hardening_failed: {error}"))?;
    serve(std::io::stdin().lock(), std::io::stdout().lock())
}

fn serve(mut input: impl Read, mut output: impl Write) -> Result<(), String> {
    let mut send = |bytes: &[u8]| {
        output
            .write_all(bytes)
            .and_then(|()| output.flush())
            .map_err(|_| "ranker_worker_output_closed".to_owned())
    };
    let (mut frame, mut bytes) = (Vec::new(), Vec::new());
    if !read_frame(&mut input, &mut frame)? {
        return Err("ranker_worker_init_missing".into());
    }
    let init = RankerWorkerInit::decode(&frame)?;
    let loaded = RankerVm::load(
        &init.source,
        &init.params_json,
        Duration::from_millis(init.wall_ms),
    );
    wire::encode_ready(loaded.as_ref().map(|_| ()), &mut bytes);
    send(&bytes)?;
    let Ok(mut vm) = loaded else {
        return Ok(());
    };
    while read_frame(&mut input, &mut frame)? {
        let snapshot = RankerSnapshot::decode(&frame)?;
        let reply = vm.score(&snapshot);
        bytes.clear();
        wire::encode_reply(&reply, &mut bytes);
        send(&bytes)?;
        if reply.is_err() {
            break;
        }
    }
    Ok(())
}

/// Run a `ranker_luau_v1` script in a hardened `<worker_exe> ranker-worker`
/// process with an empty environment, binary frames and a wall-clock kill
/// backstop.
pub fn score_luau_in_worker(
    worker_exe: &Path,
    source: &str,
    features: &BTreeMap<String, serde_json::Value>,
    timeout: Duration,
) -> Result<BTreeMap<String, f64>, Failure> {
    if timeout.is_zero() {
        return Err(Failure::Config);
    }
    if source.is_empty() || source.len() > MAX_SOURCE_BYTES {
        return Err(Failure::Input);
    }
    let (snapshot, params_json) = from_features(features)?;
    let wall_ms = u64::try_from(timeout.as_millis())
        .unwrap_or(u64::MAX)
        .max(1);
    let init = RankerWorkerInit {
        source: source.to_owned(),
        params_json,
        wall_ms,
    };

    let child = Command::new(worker_exe)
        .arg("ranker-worker")
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                Failure::Unavailable
            } else {
                Failure::Setup
            }
        })?;

    let deadline = Instant::now() + timeout.saturating_add(REPLY_GRACE);
    let mut stream = Stream::from_pipes(child, REPLY_GRACE)?;
    let (mut frame, mut reply) = (Vec::new(), Vec::new());

    init.encode(&mut frame);
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(Failure::WallTimeout);
    }
    stream.exchange_frame(&frame, &mut reply, max_ready_bytes(), remaining)?;
    match decode_ready(&reply).map_err(|_| Failure::OutputInvalid)? {
        Ok(()) => {}
        Err(error) => {
            let _ = stream.finish();
            return Err(map_luau_error(error.code));
        }
    }

    frame.clear();
    snapshot.encode(&mut frame);
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(Failure::WallTimeout);
    }
    let max_reply = max_reply_bytes(snapshot.rows.len());
    stream.exchange_frame(&frame, &mut reply, max_reply, remaining)?;
    let scores = match decode_reply(&reply).map_err(|_| Failure::OutputInvalid)? {
        Ok(scores) => scores,
        Err(error) => {
            let _ = stream.finish();
            return Err(map_luau_error(error.code));
        }
    };

    if scores.len() > MAX_RANKER_KEYS
        || scores.iter().any(|(key, value)| {
            key.is_empty() || !value.is_finite() || !snapshot.rows.iter().any(|row| row.key == *key)
        })
    {
        return Err(Failure::OutputInvalid);
    }
    stream.finish()?;
    Ok(scores)
}

#[cfg(test)]
mod tests;
