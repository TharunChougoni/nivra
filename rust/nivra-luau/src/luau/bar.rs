//! Bar strategies: the `archive_bars_luau_v1` contract.
//!
//! [`BarVm`] calls a script's `on_bars(at_ms, split, bars, execution, params,
//! state)` once per bar timestamp. [`run_bar_worker_stdio`] serves one in a
//! hardened process, so a script never shares memory with a caller that holds
//! archive credentials.

mod wire;

use super::{
    BAR_MEMORY_LIMIT, LuauError, LuauErrorCode, LuauLimits, LuauVm, MAX_EXACT, freeze_strict_table,
    params_table, whole,
    wire::{Decoded, LuauWorker, run_worker_stdio},
};
use mlua::{Buffer, Function, Lua, Table, Value};
use std::time::Duration;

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

/// Split-local causal market breadth & volatility summary attached to a daily
/// bar batch as `bars.market` (`false` in projected translation probes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BarMarket {
    pub equal_weight_ret_bps: i64,
    pub market_vol_20d_bps: i64,
    pub breadth_above_20ma_bps: i64,
    pub breadth_above_50ma_bps: i64,
    pub advancers: u64,
    pub decliners: u64,
    pub total: u64,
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
    pub market: Option<BarMarket>,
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
}

/// Copies six columns (or two when projected) into script arrays in one Luau
/// call. A Rust table write is a protected call of its own once the VM has a
/// memory limit, which made per-value copies cost more than many scripts.
/// `readf64` is captured before the script loads, so a script that shadows
/// `buffer` cannot run inside it.
const FILL_BATCH_2: &str = r#"
local readf64 = buffer.readf64
return function(c1, c2, values, len, previous)
    local stride = len * 8
    for i = 1, len do
        local off = (i - 1) * 8
        c1[i] = readf64(values, off)
        c2[i] = readf64(values, stride + off)
    end
    for i = len + 1, previous do
        c1[i] = nil
        c2[i] = nil
    end
end
"#;

const FILL_BATCH_6: &str = r#"
local readf64 = buffer.readf64
return function(c1, c2, c3, c4, c5, c6, values, len, previous)
    local s1 = len * 8
    local s2 = s1 * 2
    local s3 = s1 * 3
    local s4 = s1 * 4
    local s5 = s1 * 5
    for i = 1, len do
        local off = (i - 1) * 8
        c1[i] = readf64(values, off)
        c2[i] = readf64(values, s1 + off)
        c3[i] = readf64(values, s2 + off)
        c4[i] = readf64(values, s3 + off)
        c5[i] = readf64(values, s4 + off)
        c6[i] = readf64(values, s5 + off)
    end
    for i = len + 1, previous do
        c1[i] = nil
        c2[i] = nil
        c3[i] = nil
        c4[i] = nil
        c5[i] = nil
        c6[i] = nil
    end
end
"#;

/// The batch's values as little-endian `f64`s, the numbers a script sees.
struct Filler {
    fill_2: Function,
    fill_6: Function,
    buffer: Option<Buffer>,
    bytes: Vec<u8>,
}

impl Filler {
    fn new(lua: &Lua) -> mlua::Result<Self> {
        Ok(Self {
            fill_2: lua.load(FILL_BATCH_2).set_name("=nivra_fill2").eval()?,
            fill_6: lua.load(FILL_BATCH_6).set_name("=nivra_fill6").eval()?,
            buffer: None,
            bytes: Vec::new(),
        })
    }

    fn write_columns(&mut self, lua: &Lua, cols: &[&[i64]]) -> mlua::Result<Buffer> {
        let total_bytes: usize = cols.iter().map(|c| c.len() * 8).sum();
        self.bytes.clear();
        self.bytes.reserve(total_bytes);
        for col in cols {
            for &value in *col {
                self.bytes.extend_from_slice(&(value as f64).to_le_bytes());
            }
        }
        let buffer = match &self.buffer {
            Some(buffer) if buffer.len() >= self.bytes.len() => buffer,
            _ => self
                .buffer
                .insert(lua.create_buffer_with_capacity(self.bytes.len())?),
        };
        buffer.write_bytes(0, &self.bytes);
        Ok(buffer.clone())
    }
}

/// The names of the columns a projected batch withholds.
const DETAIL: [&str; 4] = ["open_paise", "high_paise", "low_paise", "volume"];

/// The `bars` argument. Its tables live as long as the VM, so a batch costs no
/// new tables.
struct Bars {
    table: Table,
    market: Table,
    market_shown: Option<bool>,
    id: Column,
    close: Column,
    detail: [Column; 4],
    detail_shown: Option<bool>,
    filler: Filler,
}

impl Bars {
    /// Make before the script loads; see [`FILL_BATCH_6`].
    fn new(lua: &Lua) -> mlua::Result<Self> {
        let market = lua.create_table()?;
        freeze_strict_table(lua, market.clone())?;
        let bars = Self {
            table: lua.create_table()?,
            market,
            market_shown: None,
            id: Column::new(lua)?,
            close: Column::new(lua)?,
            detail: [
                Column::new(lua)?,
                Column::new(lua)?,
                Column::new(lua)?,
                Column::new(lua)?,
            ],
            detail_shown: None,
            filler: Filler::new(lua)?,
        };
        bars.table.raw_set("id", &bars.id.table)?;
        bars.table.raw_set("close_paise", &bars.close.table)?;
        bars.table.raw_set("market", false)?;
        // The columns are read-only already, so only `bars` becomes strict.
        freeze_strict_table(lua, bars.table.clone())?;
        Ok(bars)
    }

    fn fill(&mut self, lua: &Lua, batch: &BarWorkerBatch) -> mlua::Result<()> {
        let len = batch.ids.len();
        match &batch.detail {
            Some(detail) => {
                let cols: [&[i64]; 6] = [
                    &batch.ids,
                    &batch.close_paise,
                    &detail.open_paise,
                    &detail.high_paise,
                    &detail.low_paise,
                    &detail.volume,
                ];
                let buffer = self.filler.write_columns(lua, &cols)?;
                let previous = self
                    .id
                    .len
                    .max(self.close.len)
                    .max(self.detail[0].len)
                    .max(self.detail[1].len)
                    .max(self.detail[2].len)
                    .max(self.detail[3].len);
                self.id.len = len;
                self.close.len = len;
                for col in &mut self.detail {
                    col.len = len;
                }
                self.id.table.set_readonly(false);
                self.close.table.set_readonly(false);
                for col in &self.detail {
                    col.table.set_readonly(false);
                }
                let res = self.filler.fill_6.call::<()>((
                    &self.id.table,
                    &self.close.table,
                    &self.detail[0].table,
                    &self.detail[1].table,
                    &self.detail[2].table,
                    &self.detail[3].table,
                    buffer,
                    len,
                    previous,
                ));
                self.id.table.set_readonly(true);
                self.close.table.set_readonly(true);
                for col in &self.detail {
                    col.table.set_readonly(true);
                }
                res?;
                self.table.set_readonly(false);
                let set_res: mlua::Result<()> = (|| {
                    self.table.raw_set("len", len)?;
                    if self.detail_shown != Some(true) {
                        for (name, column) in DETAIL.iter().zip(&self.detail) {
                            self.table.raw_set(*name, &column.table)?;
                        }
                        self.detail_shown = Some(true);
                    }
                    Ok(())
                })();
                self.table.set_readonly(true);
                set_res?;
            }
            None => {
                let cols: [&[i64]; 2] = [&batch.ids, &batch.close_paise];
                let buffer = self.filler.write_columns(lua, &cols)?;
                let previous = self.id.len.max(self.close.len);
                self.id.len = len;
                self.close.len = len;
                self.id.table.set_readonly(false);
                self.close.table.set_readonly(false);
                let res = self.filler.fill_2.call::<()>((
                    &self.id.table,
                    &self.close.table,
                    buffer,
                    len,
                    previous,
                ));
                self.id.table.set_readonly(true);
                self.close.table.set_readonly(true);
                res?;
                self.table.set_readonly(false);
                let set_res: mlua::Result<()> = (|| {
                    self.table.raw_set("len", len)?;
                    if self.detail_shown != Some(false) {
                        for name in DETAIL {
                            self.table.raw_set(name, false)?;
                        }
                        self.detail_shown = Some(false);
                    }
                    Ok(())
                })();
                self.table.set_readonly(true);
                set_res?;
            }
        }
        match &batch.market {
            Some(m) => {
                self.market.set_readonly(false);
                let set_m: mlua::Result<()> = (|| {
                    self.market
                        .raw_set("equal_weight_ret_bps", m.equal_weight_ret_bps as f64)?;
                    self.market
                        .raw_set("market_vol_20d_bps", m.market_vol_20d_bps as f64)?;
                    self.market
                        .raw_set("breadth_above_20ma_bps", m.breadth_above_20ma_bps as f64)?;
                    self.market
                        .raw_set("breadth_above_50ma_bps", m.breadth_above_50ma_bps as f64)?;
                    self.market.raw_set("advancers", m.advancers as f64)?;
                    self.market.raw_set("decliners", m.decliners as f64)?;
                    self.market.raw_set("total", m.total as f64)?;
                    Ok(())
                })();
                self.market.set_readonly(true);
                set_m?;
                if self.market_shown != Some(true) {
                    self.table.set_readonly(false);
                    let res = self.table.raw_set("market", &self.market);
                    self.table.set_readonly(true);
                    res?;
                    self.market_shown = Some(true);
                }
            }
            None => {
                if self.market_shown != Some(false) {
                    self.table.set_readonly(false);
                    let res = self.table.raw_set("market", false);
                    self.table.set_readonly(true);
                    res?;
                    self.market_shown = Some(false);
                }
            }
        }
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
        let vm = LuauVm::new(&LuauLimits {
            memory_limit_bytes: init.memory_limit as usize,
            max_interrupt_ticks: BAR_TICK_LIMIT,
            wall_deadline: Some(Duration::from_millis(init.wall_ms)),
            max_rings: BAR_MAX_RINGS,
            ..LuauLimits::default()
        })?;
        let params = params_table(&vm, &init.params_json)?;
        let bars = vm.run(Bars::new)?;
        vm.load(&init.source)?;
        vm.require(BAR_ENTRYPOINT)?;
        let (on_bars, state) =
            vm.run(|lua| Ok((lua.globals().get(BAR_ENTRYPOINT)?, lua.create_table()?)))?;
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
        self.vm.trusted(|lua| bars.fill(lua, batch))?;
        self.vm
            .run(|lua| {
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

impl LuauWorker for BarVm {
    const NAME: &'static str = "bar_worker";
    const ADDRESS_SPACE: u64 = WORKER_ADDRESS_SPACE;

    fn init(frame: &[u8], reply: &mut Vec<u8>) -> Decoded<Option<Self>> {
        let init = BarWorkerInit::decode(frame)?;
        match Self::new(&init) {
            Ok(vm) => {
                wire::encode_reply(&Ok(Vec::new()), reply);
                Ok(Some(vm))
            }
            Err(error) => {
                wire::encode_reply(&Err(error.into()), reply);
                Ok(None)
            }
        }
    }

    fn handle(&mut self, frame: &[u8], reply: &mut Vec<u8>) -> Decoded<bool> {
        let outcome = self
            .on_bars(&BarWorkerBatch::decode(frame)?)
            .map_err(BarWorkerFailure::from);
        wire::encode_reply(&outcome, reply);
        Ok(outcome.is_ok())
    }
}

/// Serve one strategy over stdin and stdout until stdin closes or the script
/// fails. Call it first in a process of its own: it takes away the process's
/// files, network and children before it reads anything.
pub fn run_bar_worker_stdio() -> Result<(), String> {
    run_worker_stdio::<BarVm>()
}

pub use wire::{decode_reply, max_reply_bytes};

#[cfg(test)]
mod tests;
