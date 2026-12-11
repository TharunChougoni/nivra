//! A bounded Luau VM for strategy scripts.
//!
//! A script gets the pure parts of the standard library and the frozen
//! `nivra` helpers. It has no clock, files, modules, coroutines, output or
//! random numbers. It can define globals of its own and cannot change any it
//! was given.
//!
//! The tick budget and the wall deadline are cooperative: Luau checks them at
//! loop edges, calls and pattern steps, and a single C builtin such as
//! `string.rep` runs to its end first. The memory limit bounds most builtins.
//! A host that cannot wait for the rest must run the VM in a process it can
//! kill.
//!
//! `tostring` of a table or function prints its address, and `pairs` orders
//! such keys by address. Nothing else a script can read differs between runs.

pub mod action;
pub mod bar;
mod prelude;
#[cfg(test)]
mod tests;
mod wire;

use mlua::{
    FromLuaMulti, Function, IntoLuaMulti, Lua, LuaOptions, StdLib, Table, Value,
    chunk::ChunkMode,
    state::{GcIncParams, GcMode},
};
use std::{
    cell::Cell,
    fmt,
    rc::Rc,
    time::{Duration, Instant},
};

pub const ACTION_MEMORY_LIMIT: usize = 16 * 1024 * 1024;
pub const BAR_MEMORY_LIMIT: usize = 128 * 1024 * 1024;

/// Names the script in error positions, as in `strategy:12:`.
const CHUNK: &str = "strategy";
const STRICT_METATABLE: &str = "nivra_strict_metatable";
const MAX_MESSAGE_CHARS: usize = 1024;
/// Reading the clock costs more than a tick, so most ticks skip it.
const TICKS_PER_CLOCK_READ: u64 = 16;

/// Everything the base library and mlua install that a script must not have.
const REMOVED_GLOBALS: [&str; 14] = [
    "collectgarbage",
    "debug",
    "dofile",
    "gcinfo",
    "getfenv",
    "io",
    "loadfile",
    "loadstring",
    "newproxy",
    "os",
    "package",
    "print",
    "require",
    "setfenv",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LuauLimits {
    /// Bounds the Luau heap and, separately, the memory behind `nivra.ring`.
    pub memory_limit_bytes: usize,
    /// Loop iterations and calls allowed in one invocation.
    pub max_interrupt_ticks: u64,
    /// Wall time allowed in one invocation.
    pub wall_deadline: Option<Duration>,
    /// Rings that exist at once, counting those not yet collected.
    pub max_rings: usize,
    pub max_ring_cap: usize,
    /// Longest table a `nivra` helper reads.
    pub max_stats_len: usize,
    pub max_source_bytes: usize,
}

impl Default for LuauLimits {
    fn default() -> Self {
        Self {
            memory_limit_bytes: ACTION_MEMORY_LIMIT,
            max_interrupt_ticks: 10_000_000,
            wall_deadline: Some(Duration::from_secs(2)),
            max_rings: 4096,
            max_ring_cap: 2048,
            max_stats_len: 65_536,
            max_source_bytes: 256 * 1024,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LuauErrorCode {
    LimitsInvalid,
    SourceTooLarge,
    Syntax,
    EntrypointMissing,
    InstructionLimit,
    WallDeadline,
    MemoryLimit,
    Runtime,
    /// The host passed something the script cannot be shown exactly.
    InputInvalid,
    /// The script returned something its contract does not allow.
    OutputInvalid,
}

impl LuauErrorCode {
    const ALL: [Self; 10] = [
        Self::LimitsInvalid,
        Self::SourceTooLarge,
        Self::Syntax,
        Self::EntrypointMissing,
        Self::InstructionLimit,
        Self::WallDeadline,
        Self::MemoryLimit,
        Self::Runtime,
        Self::InputInvalid,
        Self::OutputInvalid,
    ];

    /// The code a worker named.
    fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|code| code.as_str() == name)
    }

    /// Whether the strategy failed, rather than the host that ran it: only
    /// limits or input the host got wrong are not the strategy's fault.
    pub fn is_strategy_fault(self) -> bool {
        !matches!(self, Self::LimitsInvalid | Self::InputInvalid)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::LimitsInvalid => "limits_invalid",
            Self::SourceTooLarge => "source_too_large",
            Self::Syntax => "syntax_error",
            Self::EntrypointMissing => "entrypoint_missing",
            Self::InstructionLimit => "instruction_limit_exceeded",
            Self::WallDeadline => "wall_deadline_exceeded",
            Self::MemoryLimit => "memory_limit_exceeded",
            Self::Runtime => "runtime_error",
            Self::InputInvalid => "input_invalid",
            Self::OutputInvalid => "output_invalid",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LuauError {
    pub code: LuauErrorCode,
    /// The innermost script line on the stack, when there was one.
    pub line: Option<u32>,
    pub message: String,
}

impl LuauError {
    fn new(code: LuauErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            line: None,
            message: message.into(),
        }
    }

    fn from_lua(error: &mlua::Error) -> Self {
        let (mut cause, mut line) = (error, None);
        loop {
            cause = match cause {
                mlua::Error::CallbackError { traceback, cause } => {
                    line = line.or_else(|| script_position(traceback).map(|at| at.0));
                    cause
                }
                mlua::Error::WithContext { cause, .. } => cause,
                _ => break,
            };
        }
        let (code, text) = match cause {
            mlua::Error::SyntaxError { message, .. } => (LuauErrorCode::Syntax, message.clone()),
            mlua::Error::MemoryError(message) => (LuauErrorCode::MemoryLimit, message.clone()),
            mlua::Error::RuntimeError(message) => (LuauErrorCode::Runtime, message.clone()),
            other => (LuauErrorCode::Runtime, other.to_string()),
        };
        // A position that starts the message moves into `line`.
        let mut message = text.as_str();
        if let Some((at, rest)) = script_position(&text) {
            line = line.or(Some(at));
            if text.starts_with(CHUNK) {
                message = rest.strip_prefix(": ").unwrap_or(rest);
            }
        }
        let message = message
            .split("\nstack traceback:")
            .next()
            .unwrap_or_default();
        Self {
            code,
            line,
            message: message.chars().take(MAX_MESSAGE_CHARS).collect(),
        }
    }
}

impl fmt::Display for LuauError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code.as_str())?;
        if let Some(line) = self.line {
            write!(f, " at line {line}")?;
        }
        if self.message != self.code.as_str() {
            write!(f, ": {}", self.message)?;
        }
        Ok(())
    }
}

impl std::error::Error for LuauError {}

/// The first `strategy:<line>` in `text`, and what follows it.
fn script_position(text: &str) -> Option<(u32, &str)> {
    let (_, rest) = text.split_once(CHUNK)?;
    let rest = rest.strip_prefix(':')?;
    let digits = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    Some((rest[..digits].parse().ok()?, &rest[digits..]))
}

/// What one invocation has used. The interrupt and the `nivra` helpers charge
/// it, and an overrun is sticky until the next invocation, so a script cannot
/// `pcall` its way past one. The interrupt runs on every loop back-edge and
/// call, so the meter is a plain cell: its VM never leaves its thread.
struct Meter {
    max_ticks: u64,
    /// Nanoseconds one invocation may take, or `u64::MAX` for no deadline.
    wall: Cell<u64>,
    ticks: Cell<u64>,
    origin: Instant,
    /// Nanoseconds after `origin`.
    deadline: Cell<u64>,
}

impl Meter {
    fn new(limits: &LuauLimits) -> Self {
        Self {
            max_ticks: limits.max_interrupt_ticks,
            wall: Cell::new(limits.wall_deadline.map_or(u64::MAX, nanos)),
            ticks: Cell::new(0),
            origin: Instant::now(),
            deadline: Cell::new(u64::MAX),
        }
    }

    fn now(&self) -> u64 {
        nanos(self.origin.elapsed())
    }

    fn restart(&self) {
        self.ticks.set(0);
        self.deadline
            .set(self.now().saturating_add(self.wall.get()));
    }

    fn charge(&self, ticks: u64) -> mlua::Result<()> {
        let before = self.ticks.get();
        self.ticks.set(before.saturating_add(ticks));
        let read_clock = before / TICKS_PER_CLOCK_READ != (before + ticks) / TICKS_PER_CLOCK_READ;
        match self.overrun(read_clock) {
            Some(code) => Err(mlua::Error::runtime(code.as_str())),
            None => Ok(()),
        }
    }

    fn overrun(&self, read_clock: bool) -> Option<LuauErrorCode> {
        if self.ticks.get() > self.max_ticks {
            Some(LuauErrorCode::InstructionLimit)
        } else if read_clock && self.now() >= self.deadline.get() {
            Some(LuauErrorCode::WallDeadline)
        } else {
            None
        }
    }
}

fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

/// Charge every loop back-edge and call to the meter. Luau has no instruction
/// counter, so this is what makes the tick limit deterministic.
fn install_interrupt(lua: &Lua, meter: &Rc<Meter>) {
    let interrupt = Rc::clone(meter);
    lua.set_interrupt(move |lua| {
        let Err(error) = interrupt.charge(1) else {
            return Ok(mlua::VmState::Continue);
        };
        // A builtin or a `nivra` helper may be running on top of the script.
        let line = (0..4).find_map(|level| {
            lua.inspect_stack(level, |at| {
                let in_script = at.source().short_src.as_deref() == Some(CHUNK);
                at.current_line().filter(|_| in_script)
            })?
        });
        Err(match line {
            Some(line) => mlua::Error::runtime(format!("{CHUNK}:{line}: {error}")),
            None => error,
        })
    });
}

/// One script's VM. It stays on the thread that made it.
pub struct LuauVm {
    lua: Lua,
    meter: Rc<Meter>,
    max_source_bytes: usize,
}

impl LuauVm {
    pub fn new(limits: &LuauLimits) -> Result<Self, LuauError> {
        // mlua reads a zero limit as no limit.
        if limits.memory_limit_bytes == 0 {
            return Err(LuauError::new(
                LuauErrorCode::LimitsInvalid,
                "memory_limit_bytes must be positive",
            ));
        }
        let meter = Rc::new(Meter::new(limits));
        let lua = Self::sandboxed(limits, &meter).map_err(|error| LuauError::from_lua(&error))?;
        Ok(Self {
            lua,
            meter,
            max_source_bytes: limits.max_source_bytes,
        })
    }

    fn sandboxed(limits: &LuauLimits, meter: &Rc<Meter>) -> mlua::Result<Lua> {
        let libraries = StdLib::TABLE
            | StdLib::STRING
            | StdLib::MATH
            | StdLib::UTF8
            | StdLib::BIT
            | StdLib::BUFFER
            | StdLib::VECTOR;
        let lua = Lua::new_with(libraries, LuaOptions::default())?;
        lua.set_memory_limit(limits.memory_limit_bytes)?;
        // Luau does not collect when an allocation hits the limit. Its default
        // lets garbage double the heap first, which would fail a script that
        // holds well under half of the limit.
        lua.gc_set_mode(GcMode::Incremental(
            GcIncParams::default().goal(110).step_multiplier(400),
        ));
        install_interrupt(&lua, meter);
        let globals = lua.globals();
        for name in REMOVED_GLOBALS {
            globals.raw_remove(name)?;
        }
        let math: Table = globals.raw_get("math")?;
        math.raw_remove("random")?;
        math.raw_remove("randomseed")?;
        let nivra = prelude::table(&lua, limits, meter)?;
        globals.raw_set("nivra", freeze_strict_table(&lua, nivra)?)?;
        lua.sandbox(true)?;
        Ok(lua)
    }

    /// Run trusted Luau whose work is bounded by its inputs, such as copying a
    /// batch into the script's tables. The interrupt is off, so it costs the
    /// script no ticks, as the same copy done from Rust would not. It must not
    /// call anything the script can reach or replace.
    fn trusted<R>(&self, body: impl FnOnce(&Lua) -> mlua::Result<R>) -> Result<R, LuauError> {
        self.lua.remove_interrupt();
        let result = body(&self.lua);
        install_interrupt(&self.lua, &self.meter);
        result.map_err(|error| LuauError::from_lua(&error))
    }

    /// Change the wall time of every later invocation.
    fn set_wall(&self, wall: Duration) {
        self.meter.wall.set(nanos(wall));
    }

    /// Compile a script and run its top level, which defines its entrypoints.
    pub fn load(&self, source: &str) -> Result<(), LuauError> {
        if source.len() > self.max_source_bytes {
            return Err(LuauError::new(
                LuauErrorCode::SourceTooLarge,
                format!("{} bytes, limit {}", source.len(), self.max_source_bytes),
            ));
        }
        // Text mode only: Luau does not verify bytecode.
        self.run(|lua| {
            lua.load(source)
                .set_name(format!("={CHUNK}"))
                .set_mode(ChunkMode::Text)
                .exec()
        })
    }

    pub fn has_function(&self, name: &str) -> bool {
        matches!(self.lua.globals().get(name), Ok(mlua::Value::Function(_)))
    }

    /// Call one of the script's global functions as one invocation.
    pub fn call<R: FromLuaMulti>(
        &self,
        name: &str,
        args: impl IntoLuaMulti,
    ) -> Result<R, LuauError> {
        self.require(name)?;
        self.run(|lua| lua.globals().get::<Function>(name)?.call(args))
    }

    /// Run `body` as one invocation with a fresh budget. Build the inputs,
    /// call the script and read its result inside one `body`, because reading
    /// a script's table can run the script's metamethods.
    pub fn run<R>(&self, body: impl FnOnce(&Lua) -> mlua::Result<R>) -> Result<R, LuauError> {
        self.meter.restart();
        let result = body(&self.lua);
        // Checked on success too, for a script that caught the overrun.
        match (self.meter.overrun(true), result) {
            (None, Ok(value)) => Ok(value),
            (None, Err(error)) => Err(LuauError::from_lua(&error)),
            (Some(code), result) => Err(LuauError {
                code,
                line: result.err().and_then(|e| LuauError::from_lua(&e).line),
                message: code.as_str().into(),
            }),
        }
    }

    fn require(&self, name: &str) -> Result<(), LuauError> {
        if self.has_function(name) {
            return Ok(());
        }
        Err(LuauError::new(
            LuauErrorCode::EntrypointMissing,
            format!("the script must define function {name}"),
        ))
    }
}

/// Compile and initialise a script in a VM of its own, and check that it
/// defines every function in `required_globals`.
pub fn compile_check(
    source: &str,
    required_globals: &[&str],
    limits: &LuauLimits,
) -> Result<(), LuauError> {
    let vm = LuauVm::new(limits)?;
    vm.load(source)?;
    required_globals
        .iter()
        .try_for_each(|name| vm.require(name))
}

/// Make a host-built table, and every table inside it, read-only, and make
/// reading a key it does not have an error instead of `nil`. Returns the same
/// table.
///
/// `#`, `pairs`, `ipairs` and generic `for` work as on any table. A key whose
/// value is nil is absent, so a script reads an optional one with
/// `rawget(t, key)`. `table.clone` gives the script a copy it can change.
pub fn freeze_strict_table(lua: &Lua, table: Table) -> mlua::Result<Table> {
    freeze_with(&table, &strict_metatable(lua)?)?;
    Ok(table)
}

/// The metatable that makes reading a missing key an error.
fn strict_metatable(lua: &Lua) -> mlua::Result<Table> {
    if let Some(metatable) = lua.named_registry_value::<Option<Table>>(STRICT_METATABLE)? {
        return Ok(metatable);
    }
    // Written in Luau because only a Luau error can carry the position of the
    // script line that read the key.
    let metatable: Table = lua
        .load(
            r#"
            return table.freeze({
                __index = function(_, key)
                    error("unknown field: " .. tostring(key), 2)
                end,
            })
            "#,
        )
        .set_name("=nivra")
        .eval()?;
    lua.set_named_registry_value(STRICT_METATABLE, &metatable)?;
    Ok(metatable)
}

fn freeze_with(table: &Table, metatable: &Table) -> mlua::Result<()> {
    // Already frozen, which also ends a cycle.
    if table.is_readonly() {
        return Ok(());
    }
    table.set_metatable(Some(metatable.clone()))?;
    table.set_readonly(true);
    table.for_each(|_: mlua::Value, value: mlua::Value| match value {
        mlua::Value::Table(inner) => freeze_with(&inner, metatable),
        _ => Ok(()),
    })
}

pub fn check_finite_f64(value: f64, label: &str) -> Result<f64, String> {
    if value.is_finite() {
        Ok(value)
    } else {
        Err(format!("{label} must be finite, got {value}"))
    }
}

/// Every whole number up to this size is exact in `f64`.
const MAX_EXACT: i64 = 1 << 53;

pub fn check_exact_i64(value: f64, label: &str) -> Result<i64, String> {
    check_finite_f64(value, label)?;
    if value.fract() != 0.0 {
        return Err(format!("{label} must be a whole number, got {value}"));
    }
    if value.abs() > MAX_EXACT as f64 {
        return Err(format!("{label} is too large to be exact, got {value}"));
    }
    Ok(value as i64)
}

/// Parse a strategy's parameters into the strict read-only table it sees.
fn params_table(vm: &LuauVm, json: &str) -> Result<Table, LuauError> {
    let params = serde_json::from_str(json)
        .ok()
        .filter(serde_json::Value::is_object)
        .ok_or_else(|| LuauError::new(LuauErrorCode::InputInvalid, "params must be an object"))?;
    vm.run(|lua| match json_value(lua, &params)? {
        Value::Table(params) => freeze_strict_table(lua, params),
        _ => Err(mlua::Error::runtime("params must be an object")),
    })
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

/// The script engine's version, for hashing into what a strategy was accepted
/// against. A test keeps it equal to the locked dependencies.
pub fn luau_runtime_fingerprint() -> &'static str {
    "mlua-0.12.3+luau-0.748"
}
