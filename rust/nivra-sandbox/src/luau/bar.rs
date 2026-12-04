//! Bar strategies: the `archive_bars_luau_v1` contract.
//!
//! [`BarVm`] calls a script's `on_bars(at_ms, split, bars, execution, params,
//! state)` once per bar timestamp. [`run_bar_worker_stdio`] serves one in a
//! hardened process, so a script never shares memory with a caller that holds
//! archive credentials.

mod wire;

use super::{
    BAR_MEMORY_LIMIT, LuauError, LuauErrorCode, LuauLimits, LuauVm, MAX_EXACT, check_exact_i64,
    freeze_strict_table,
};
use mlua::{Function, Lua, Table, Value};
use std::{
    io::{Read, Write},
    time::Duration,
};

pub const BAR_ENTRYPOINT: &str = "on_bars";
pub const BAR_TICK_LIMIT: u64 = 50_000_000;
/// Two rolling windows for each of the archive's cash equities fit several
/// times over. The memory behind the rings has its own limit.
const BAR_MAX_RINGS: usize = 32_768;
pub const MAX_TARGET_UNITS: u64 = 1_000_000;
/// Room for a full script heap, full rings, the binary and one frame.
const WORKER_ADDRESS_SPACE: u64 = 2 * BAR_MEMORY_LIMIT as u64 + 256 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarSplit {
    Training,
    Test,
}

/// What a worker needs before its first batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BarWorkerInit {
    pub source: String,
    pub params_json: String,
    /// At most [`BAR_MEMORY_LIMIT`].
    pub memory_limit: u64,
    /// Wall time of one call.
    pub wall_ms: u64,
}

/// The bars of one timestamp as equal-length columns, one row per instrument,
/// in ascending `ids` order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BarWorkerBatch {
    pub at_ms: i64,
    pub split: BarSplit,
    pub ids: Vec<i64>,
    pub close_paise: Vec<i64>,
    /// `None` in a projected batch, which shows a script only what a live
    /// quote observation has. The values never reach the worker.
    pub detail: Option<BarDetail>,
    pub execution: Option<BarExecution>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BarDetail {
    pub open_paise: Vec<i64>,
    pub high_paise: Vec<i64>,
    pub low_paise: Vec<i64>,
    pub volume: Vec<i64>,
}

/// The trusted paper book before this batch's targets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BarExecution {
    /// The book restarted with this batch.
    pub reset: bool,
    pub cash_paise: i64,
    pub positions: Vec<BarPosition>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BarPosition {
    pub id: i64,
    pub units: u64,
    pub entry_paise: i64,
}

/// Target units by 0-based batch row, in row order, or why the script failed.
pub type BarWorkerReply = Result<Vec<(usize, u64)>, BarWorkerFailure>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BarWorkerFailure {
    /// A [`LuauErrorCode`] name.
    pub code: String,
    pub message: String,
}

impl From<LuauError> for BarWorkerFailure {
    fn from(error: LuauError) -> Self {
        Self {
            code: error.code.as_str().into(),
            message: match error.line {
                Some(line) => format!("line {line}: {}", error.message),
                None => error.message,
            },
        }
    }
}

/// A read-only array that each batch overwrites.
struct Column {
    table: Table,
    len: usize,
}

impl Column {
    fn new(lua: &Lua) -> mlua::Result<Self> {
        let table = lua.create_table()?;
        table.set_readonly(true);
        Ok(Self { table, len: 0 })
    }

    fn fill(&mut self, values: &[i64]) -> mlua::Result<()> {
        self.table.set_readonly(false);
        let previous = std::mem::replace(&mut self.len, values.len());
        for (index, value) in values.iter().enumerate() {
            self.table.raw_set(index + 1, *value as f64)?;
        }
        for index in values.len()..previous {
            self.table.raw_set(index + 1, Value::Nil)?;
        }
        self.table.set_readonly(true);
        Ok(())
    }
}

/// The names of the columns a projected batch withholds.
const DETAIL: [&str; 4] = ["open_paise", "high_paise", "low_paise", "volume"];

/// The `bars` argument. Its tables live as long as the VM, so a batch costs no
/// new tables.
struct Bars {
    table: Table,
    id: Column,
    close: Column,
    detail: [Column; 4],
}

impl Bars {
    fn new(lua: &Lua) -> mlua::Result<Self> {
        let bars = Self {
            table: lua.create_table()?,
            id: Column::new(lua)?,
            close: Column::new(lua)?,
            detail: [
                Column::new(lua)?,
                Column::new(lua)?,
                Column::new(lua)?,
                Column::new(lua)?,
            ],
        };
        bars.table.raw_set("id", &bars.id.table)?;
        bars.table.raw_set("close_paise", &bars.close.table)?;
        // The columns are read-only already, so only `bars` becomes strict.
        freeze_strict_table(lua, bars.table.clone())?;
        Ok(bars)
    }

    fn fill(&mut self, batch: &BarWorkerBatch) -> mlua::Result<()> {
        self.id.fill(&batch.ids)?;
        self.close.fill(&batch.close_paise)?;
        self.table.set_readonly(false);
        self.table.raw_set("len", batch.ids.len())?;
        match &batch.detail {
            Some(detail) => {
                for ((name, column), values) in
                    DETAIL.iter().zip(&mut self.detail).zip(detail.columns())
                {
                    column.fill(values)?;
                    self.table.raw_set(*name, &column.table)?;
                }
            }
            None => {
                for name in DETAIL {
                    self.table.raw_set(name, false)?;
                }
            }
        }
        self.table.set_readonly(true);
        Ok(())
    }
}

impl BarDetail {
    /// In the order of [`DETAIL`].
    fn columns(&self) -> [&Vec<i64>; 4] {
        [
            &self.open_paise,
            &self.high_paise,
            &self.low_paise,
            &self.volume,
        ]
    }
}

impl BarWorkerBatch {
    fn check(&self) -> Result<(), LuauError> {
        let detail = self.detail.iter().flat_map(BarDetail::columns);
        let columns = || detail.clone().chain([&self.close_paise]);
        let positions = self.execution.iter().flat_map(|e| &e.positions);
        let exact = |value: &i64| value.unsigned_abs() <= MAX_EXACT.unsigned_abs();
        let problem = if self.ids.first().is_some_and(|id| *id < 1)
            || self.ids.windows(2).any(|pair| pair[0] >= pair[1])
        {
            "bar ids must be positive and ascending"
        } else if columns().any(|column| column.len() != self.ids.len()) {
            "bar columns must have the same length"
        } else if !columns().flatten().chain(&self.ids).all(exact)
            || !exact(&self.at_ms)
            || !self.execution.iter().all(|e| exact(&e.cash_paise))
            || !positions.clone().all(|p| {
                exact(&p.id) && exact(&p.entry_paise) && p.units <= MAX_EXACT.unsigned_abs()
            })
        {
            "a bar value is too large to be exact"
        } else {
            return Ok(());
        };
        Err(LuauError::new(LuauErrorCode::InputInvalid, problem))
    }
}

/// One bar strategy with its `state`, which lasts from the first batch to the
/// last one.
pub struct BarVm {
    vm: LuauVm,
    on_bars: Function,
    bars: Bars,
    params: Table,
    state: Table,
}

impl BarVm {
    pub fn new(init: &BarWorkerInit) -> Result<Self, LuauError> {
        if init.memory_limit > BAR_MEMORY_LIMIT as u64 || init.wall_ms == 0 {
            return Err(LuauError::new(
                LuauErrorCode::LimitsInvalid,
                "memory_limit or wall_ms is out of range",
            ));
        }
        let params = serde_json::from_str(&init.params_json)
            .ok()
            .filter(serde_json::Value::is_object)
            .ok_or_else(|| {
                LuauError::new(LuauErrorCode::InputInvalid, "params must be an object")
            })?;
        let vm = LuauVm::new(&LuauLimits {
            memory_limit_bytes: init.memory_limit as usize,
            max_interrupt_ticks: BAR_TICK_LIMIT,
            wall_deadline: Some(Duration::from_millis(init.wall_ms)),
            max_rings: BAR_MAX_RINGS,
            ..LuauLimits::default()
        })?;
        vm.load(&init.source)?;
        vm.require(BAR_ENTRYPOINT)?;
        let (on_bars, bars, params, state) = vm.run(|lua| {
            let params = match json_value(lua, &params)? {
                Value::Table(params) => freeze_strict_table(lua, params)?,
                _ => return Err(mlua::Error::runtime("params must be an object")),
            };
            Ok((
                lua.globals().get(BAR_ENTRYPOINT)?,
                Bars::new(lua)?,
                params,
                lua.create_table()?,
            ))
        })?;
        Ok(Self {
            vm,
            on_bars,
            bars,
            params,
            state,
        })
    }

    /// Show the script one batch and read its targets. After an error the
    /// script's `state` is whatever the failed call left, so drop the VM.
    pub fn on_bars(&mut self, batch: &BarWorkerBatch) -> Result<Vec<(usize, u64)>, LuauError> {
        batch.check()?;
        let (bars, on_bars) = (&mut self.bars, &self.on_bars);
        self.vm
            .run(|lua| {
                bars.fill(batch)?;
                let split = match batch.split {
                    BarSplit::Training => "training",
                    BarSplit::Test => "test",
                };
                let execution = match &batch.execution {
                    Some(execution) => Value::Table(execution_table(lua, execution)?),
                    None => Value::Boolean(false),
                };
                let returned = on_bars.call::<Value>((
                    batch.at_ms as f64,
                    split,
                    &bars.table,
                    execution,
                    &self.params,
                    &self.state,
                ))?;
                targets(&returned, &batch.ids)
            })?
            .map_err(|message| LuauError::new(LuauErrorCode::OutputInvalid, message))
    }
}

fn execution_table(lua: &Lua, execution: &BarExecution) -> mlua::Result<Table> {
    let (held, entry) = (lua.create_table()?, lua.create_table()?);
    for position in &execution.positions {
        held.raw_set(position.id, position.units as f64)?;
        entry.raw_set(position.id, position.entry_paise as f64)?;
    }
    // Read-only before the strict pass, so a name that is not held reads nil.
    held.set_readonly(true);
    entry.set_readonly(true);
    let table = lua.create_table()?;
    table.raw_set("reset", execution.reset)?;
    table.raw_set("cash_paise", execution.cash_paise as f64)?;
    table.raw_set("held", held)?;
    table.raw_set("entry_paise", entry)?;
    freeze_strict_table(lua, table)
}

/// A null member is absent, as a nil field is. A null in an array would leave
/// a hole, so it is refused.
fn json_value(lua: &Lua, value: &serde_json::Value) -> mlua::Result<Value> {
    use serde_json::Value as Json;
    Ok(match value {
        Json::Null => Value::Nil,
        Json::Bool(value) => Value::Boolean(*value),
        Json::Number(number) => {
            let exact = number.is_f64()
                || number
                    .as_i64()
                    .is_some_and(|value| value.unsigned_abs() <= MAX_EXACT.unsigned_abs());
            if !exact {
                return Err(mlua::Error::runtime(format!(
                    "params number {number} is too large to be exact"
                )));
            }
            Value::Number(number.as_f64().unwrap_or(f64::NAN))
        }
        Json::String(value) => Value::String(lua.create_string(value)?),
        Json::Array(values) => {
            let table = lua.create_table()?;
            for (index, value) in values.iter().enumerate() {
                if value.is_null() {
                    return Err(mlua::Error::runtime("params arrays cannot hold null"));
                }
                table.raw_set(index + 1, json_value(lua, value)?)?;
            }
            Value::Table(table)
        }
        Json::Object(members) => {
            let table = lua.create_table()?;
            for (name, value) in members {
                table.raw_set(name.as_str(), json_value(lua, value)?)?;
            }
            Value::Table(table)
        }
    })
}

/// Resolve returned `{ id, units }` targets to batch rows. The inner error
/// says what the script returned wrongly.
fn targets(returned: &Value, ids: &[i64]) -> mlua::Result<Result<Vec<(usize, u64)>, String>> {
    let Value::Table(list) = returned else {
        return Ok(Err(format!(
            "{BAR_ENTRYPOINT} must return an array of targets, got {}",
            returned.type_name()
        )));
    };
    let mut rows = Vec::new();
    let mut last = 0;
    for entry in list.pairs::<Value, Value>() {
        let (key, entry) = entry?;
        if rows.len() == ids.len() {
            return Ok(Err("more targets than bars".into()));
        }
        let target = whole(&key, "target position").and_then(|position| {
            last = last.max(position);
            target(&entry, ids)
        });
        match target {
            Ok(target) => rows.push(target),
            Err(message) => return Ok(Err(message)),
        }
    }
    // The keys of a table are distinct, so this leaves exactly 1 to the count.
    if last != rows.len() as i64 {
        return Ok(Err("targets must be an array without gaps".into()));
    }
    rows.sort_unstable();
    if let Some(pair) = rows.windows(2).find(|pair| pair[0].0 == pair[1].0) {
        return Ok(Err(format!("two targets for id {}", ids[pair[0].0])));
    }
    Ok(Ok(rows))
}

fn target(entry: &Value, ids: &[i64]) -> Result<(usize, u64), String> {
    let Value::Table(entry) = entry else {
        return Err(format!(
            "a target must be a table, got {}",
            entry.type_name()
        ));
    };
    let field = |name: &str| {
        let value = entry.raw_get::<Value>(name).map_err(|e| e.to_string())?;
        whole(&value, &format!("target {name}"))
    };
    let (id, units) = (field("id")?, field("units")?);
    let row = ids
        .binary_search(&id)
        .map_err(|_| format!("id {id} has no bar in this batch"))?;
    match u64::try_from(units) {
        Ok(units) if units <= MAX_TARGET_UNITS => Ok((row, units)),
        _ => Err(format!(
            "units for id {id} must be from 0 to {MAX_TARGET_UNITS}, got {units}"
        )),
    }
}

fn whole(value: &Value, label: &str) -> Result<i64, String> {
    match value {
        Value::Integer(value) => check_exact_i64(*value as f64, label),
        Value::Number(value) => check_exact_i64(*value, label),
        other => Err(format!(
            "{label} must be a number, got {}",
            other.type_name()
        )),
    }
}

/// Serve one strategy over stdin and stdout until stdin closes or the script
/// fails. Call it first in a process of its own: it takes away the process's
/// files, network and children before it reads anything.
pub fn run_bar_worker_stdio() -> Result<(), String> {
    crate::hardening::apply_worker_hardening(WORKER_ADDRESS_SPACE)
        .map_err(|error| format!("bar_worker_hardening_failed: {error}"))?;
    serve(std::io::stdin().lock(), std::io::stdout().lock())
}

fn serve(mut input: impl Read, mut output: impl Write) -> Result<(), String> {
    let mut frame = Vec::new();
    let mut send = |reply: &BarWorkerReply| {
        let mut bytes = Vec::new();
        wire::encode_reply(reply, &mut bytes);
        output
            .write_all(&bytes)
            .and_then(|()| output.flush())
            .map_err(|_| "bar_worker_output_closed".to_owned())
    };
    if !wire::read_frame(&mut input, &mut frame)? {
        return Err("bar_worker_init_missing".into());
    }
    let mut vm = match BarVm::new(&BarWorkerInit::decode(&frame)?) {
        Ok(vm) => vm,
        Err(error) => return send(&Err(error.into())),
    };
    send(&Ok(Vec::new()))?;
    while wire::read_frame(&mut input, &mut frame)? {
        let reply = vm
            .on_bars(&BarWorkerBatch::decode(&frame)?)
            .map_err(BarWorkerFailure::from);
        send(&reply)?;
        if reply.is_err() {
            break;
        }
    }
    Ok(())
}

pub use wire::{decode_reply, max_reply_bytes};

#[cfg(test)]
mod tests;
