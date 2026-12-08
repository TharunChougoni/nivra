//! The `nivra` table: `nivra_core::quant` for scripts, plus a few table helpers.
//!
//! Arguments are strict. A numeric string is not a number, a price or a time
//! must be a whole number, and an undefined statistic is `nil`.

use super::{LuauLimits, MAX_EXACT, Meter, check_exact_i64, check_finite_f64};
use mlua::{Error, FromLua, Function, Lua, MetaMethod, Table, UserData, UserDataMethods, Value};
use nivra_core::quant::{self, OptionKind, RingStats, TickRounding};
use std::{
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};

/// Numbers ascending, then strings by byte. The keys of a table are distinct,
/// so this order is total. It is Luau so that its time and memory count.
const SORTED_KEYS: &str = r#"
return function(t)
    local numbers, strings = {}, {}
    for key in next, t do
        local kind = type(key)
        if kind == "number" then
            table.insert(numbers, key)
        elseif kind == "string" then
            table.insert(strings, key)
        else
            error("sorted_keys needs number or string keys, got " .. kind, 2)
        end
    end
    table.sort(numbers)
    table.sort(strings)
    return table.move(strings, 1, #strings, #numbers + 1, numbers)
end
"#;

/// Values a Rust helper walks for one tick, about the work of a loop step.
const VALUES_PER_TICK: usize = 16;
/// A ring slot holds a value and a true range.
const RING_SLOT_BYTES: usize = 2 * size_of::<f64>();

pub(super) fn table(lua: &Lua, limits: &LuauLimits, meter: &Rc<Meter>) -> mlua::Result<Table> {
    let nivra = lua.create_table()?;
    prices(lua, &nivra)?;
    time(lua, &nivra)?;
    nivra.raw_set("math", math(lua)?)?;
    nivra.raw_set("options", options(lua)?)?;
    nivra.raw_set("stats", stats(lua, limits, meter)?)?;
    let sorted_keys: Function = lua.load(SORTED_KEYS).set_name("=nivra").eval()?;
    nivra.raw_set("sorted_keys", sorted_keys)?;
    nivra.raw_set("ring", ring(lua, limits, meter)?)?;
    for (name, side) in [("buy", Side::Buy), ("sell", Side::Sell)] {
        nivra.raw_set(
            name,
            lua.create_function(move |lua, spec: Table| action(lua, side, &spec))?,
        )?;
    }
    Ok(nivra)
}

// ---- Arguments ----

/// A number. Unlike mlua's `f64`, not a string that looks like one.
struct Num(f64);

impl FromLua for Num {
    fn from_lua(value: Value, _: &Lua) -> mlua::Result<Self> {
        number(&value)
            .map(Self)
            .ok_or_else(|| conversion(&value, "number"))
    }
}

/// A whole number that `f64` holds exactly.
struct Whole(i64);

impl FromLua for Whole {
    fn from_lua(value: Value, lua: &Lua) -> mlua::Result<Self> {
        let Num(number) = Num::from_lua(value, lua)?;
        check_exact_i64(number, "argument")
            .map(Self)
            .map_err(Error::external)
    }
}

/// A count or a 1-based position.
struct Count(usize);

impl FromLua for Count {
    fn from_lua(value: Value, lua: &Lua) -> mlua::Result<Self> {
        let Whole(whole) = Whole::from_lua(value, lua)?;
        usize::try_from(whole)
            .map(Self)
            .map_err(|_| Error::external(format!("argument must not be negative, got {whole}")))
    }
}

struct Rounding(TickRounding);

impl FromLua for Rounding {
    fn from_lua(value: Value, _: &Lua) -> mlua::Result<Self> {
        Ok(Self(match text(&value).as_deref() {
            Some("down") => TickRounding::Down,
            Some("up") => TickRounding::Up,
            Some("nearest") => TickRounding::Nearest,
            _ => return Err(conversion(&value, "\"down\", \"up\" or \"nearest\"")),
        }))
    }
}

struct Kind(OptionKind);

impl FromLua for Kind {
    fn from_lua(value: Value, _: &Lua) -> mlua::Result<Self> {
        Ok(Self(match text(&value).as_deref() {
            Some("call" | "CE") => OptionKind::Call,
            Some("put" | "PE") => OptionKind::Put,
            _ => return Err(conversion(&value, "\"call\", \"put\", \"CE\" or \"PE\"")),
        }))
    }
}

fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Integer(value) => Some(*value as f64),
        Value::Number(value) => Some(*value),
        _ => None,
    }
}

fn text(value: &Value) -> Option<String> {
    value.as_string()?.to_str().ok().map(|text| text.to_owned())
}

fn conversion(value: &Value, expected: &str) -> Error {
    Error::FromLuaConversionError {
        from: value.type_name(),
        to: expected.into(),
        message: None,
    }
}

/// A price or time on its way to a script, which must not be rounded.
fn exact(value: i64) -> mlua::Result<i64> {
    if value.unsigned_abs() > MAX_EXACT.unsigned_abs() {
        return Err(Error::runtime("price_out_of_range"));
    }
    Ok(value)
}

// ---- Prices, time, special functions and options ----

fn prices(lua: &Lua, nivra: &Table) -> mlua::Result<()> {
    nivra.raw_set(
        "adjust_tick_paise",
        lua.create_function(
            |_, (price, bps, tick, mode): (Whole, Num, Whole, Rounding)| {
                quant::adjust_tick_paise(price.0, bps.0, tick.0, mode.0)
                    .map_err(Error::runtime)
                    .and_then(exact)
            },
        )?,
    )?;
    nivra.raw_set(
        "round_tick_paise",
        lua.create_function(|_, (price, tick, mode): (Whole, Whole, Rounding)| {
            quant::round_tick_paise(price.0, tick.0, mode.0)
                .map_err(Error::runtime)
                .and_then(exact)
        })?,
    )?;
    nivra.raw_set(
        "bps_diff",
        lua.create_function(|_, (a, b): (Num, Num)| Ok(quant::bps_diff(a.0, b.0)))?,
    )
}

fn time(lua: &Lua, nivra: &Table) -> mlua::Result<()> {
    nivra.raw_set(
        "ist_minute",
        lua.create_function(|_, at: Whole| Ok(quant::ist_minute(at.0)))?,
    )?;
    nivra.raw_set(
        "ist_day",
        lua.create_function(|_, at: Whole| Ok(quant::ist_day(at.0)))?,
    )?;
    nivra.raw_set(
        "ist_cutoff_ms",
        lua.create_function(|_, (at, hour, minute): (Whole, Whole, Whole)| {
            let (Ok(hour), Ok(minute)) = (hour.0.try_into(), minute.0.try_into()) else {
                return Ok(None);
            };
            Ok(quant::ist_cutoff_ms(at.0, hour, minute))
        })?,
    )
}

fn math(lua: &Lua) -> mlua::Result<Table> {
    let math = lua.create_table()?;
    type Unary = fn(f64) -> f64;
    let unary: [(&str, Unary); 4] = [
        ("log1p", quant::log1p),
        ("expm1", quant::expm1),
        ("erf", quant::erf),
        ("norm_cdf", quant::norm_cdf),
    ];
    for (name, f) in unary {
        math.raw_set(name, lua.create_function(move |_, x: Num| Ok(f(x.0)))?)?;
    }
    math.raw_set(
        "hypot",
        lua.create_function(|_, (x, y): (Num, Num)| Ok(quant::hypot(x.0, y.0)))?,
    )?;
    math.raw_set(
        "norm_inv",
        lua.create_function(|_, p: Num| Ok(quant::norm_inv(p.0)))?,
    )?;
    Ok(math)
}

fn options(lua: &Lua) -> mlua::Result<Table> {
    type Terms = (Kind, Num, Num, Num, Num, Num);
    let options = lua.create_table()?;
    options.raw_set(
        "bs_price",
        lua.create_function(|_, (kind, spot, strike, t, rate, vol): Terms| {
            Ok(quant::bs_price(
                kind.0, spot.0, strike.0, t.0, rate.0, vol.0,
            ))
        })?,
    )?;
    options.raw_set(
        "bs_iv",
        lua.create_function(|_, (kind, price, spot, strike, t, rate): Terms| {
            Ok(quant::bs_iv(kind.0, price.0, spot.0, strike.0, t.0, rate.0))
        })?,
    )?;
    options.raw_set(
        "bs_greeks",
        lua.create_function(|lua, (kind, spot, strike, t, rate, vol): Terms| {
            quant::bs_greeks(kind.0, spot.0, strike.0, t.0, rate.0, vol.0)
                .map(|greeks| {
                    lua.create_table_from([
                        ("delta", greeks.delta),
                        ("gamma", greeks.gamma),
                        ("theta", greeks.theta),
                        ("vega", greeks.vega),
                    ])
                })
                .transpose()
        })?,
    )?;
    Ok(options)
}

// ---- Statistics ----

/// Reads a script's array into Rust memory, which the VM's limit does not see.
#[derive(Clone)]
struct Reader {
    meter: Rc<Meter>,
    max_len: usize,
}

impl Reader {
    fn series(&self, table: &Table) -> mlua::Result<Vec<f64>> {
        let len = table.raw_len();
        if len > self.max_len {
            return Err(Error::runtime(format!(
                "series_too_long: {len} values, limit {}",
                self.max_len
            )));
        }
        charge_walk(&self.meter, len)?;
        (1..=len)
            .map(|index| {
                let value: Value = table.raw_get(index)?;
                number(&value).ok_or_else(|| {
                    Error::runtime(format!(
                        "series value {index} must be a number, got {}",
                        value.type_name()
                    ))
                })
            })
            .collect()
    }
}

fn charge_walk(meter: &Meter, values: usize) -> mlua::Result<()> {
    meter.charge((values / VALUES_PER_TICK) as u64)
}

fn stats(lua: &Lua, limits: &LuauLimits, meter: &Rc<Meter>) -> mlua::Result<Table> {
    let reader = Reader {
        meter: Rc::clone(meter),
        max_len: limits.max_stats_len,
    };
    let stats = lua.create_table()?;
    type Statistic = fn(&[f64]) -> Option<f64>;
    let whole_series: [(&str, Statistic); 3] = [
        ("mean", quant::mean),
        ("median", quant::median),
        ("mad", quant::mad),
    ];
    for (name, f) in whole_series {
        let reader = reader.clone();
        stats.raw_set(
            name,
            lua.create_function(move |_, xs: Table| Ok(f(&reader.series(&xs)?)))?,
        )?;
    }
    type Spread = fn(&[f64], usize) -> Option<f64>;
    let spreads: [(&str, Spread); 2] = [("var", quant::var), ("std", quant::std)];
    for (name, f) in spreads {
        let reader = reader.clone();
        stats.raw_set(
            name,
            lua.create_function(move |_, (xs, ddof): (Table, Option<Count>)| {
                Ok(f(&reader.series(&xs)?, ddof.map_or(0, |ddof| ddof.0)))
            })?,
        )?;
    }
    let read = reader.clone();
    stats.raw_set(
        "quantile",
        lua.create_function(move |_, (xs, q): (Table, Num)| {
            Ok(quant::quantile(&read.series(&xs)?, q.0))
        })?,
    )?;
    let read = reader.clone();
    stats.raw_set(
        "zscore",
        lua.create_function(move |_, (x, xs): (Num, Table)| {
            Ok(quant::zscore(x.0, &read.series(&xs)?))
        })?,
    )?;
    let read = reader.clone();
    stats.raw_set(
        "corr",
        lua.create_function(move |_, (xs, ys): (Table, Table)| {
            Ok(quant::corr(&read.series(&xs)?, &read.series(&ys)?))
        })?,
    )?;
    let read = reader.clone();
    stats.raw_set(
        "ols",
        lua.create_function(move |lua, (xs, ys): (Table, Table)| {
            quant::ols(&read.series(&xs)?, &read.series(&ys)?)
                .map(|fit| {
                    lua.create_table_from([
                        ("slope", fit.slope),
                        ("intercept", fit.intercept),
                        ("r2", fit.r2),
                    ])
                })
                .transpose()
        })?,
    )?;
    Ok(stats)
}

// ---- Rolling windows ----

/// Rings alive in one VM, and the memory reserved for them outside its heap.
#[derive(Default)]
struct RingUse {
    count: AtomicUsize,
    bytes: AtomicUsize,
}

struct Ring {
    stats: RingStats,
    used: Arc<RingUse>,
    meter: Rc<Meter>,
}

impl Drop for Ring {
    fn drop(&mut self) {
        self.used.count.fetch_sub(1, Relaxed);
        self.used
            .bytes
            .fetch_sub(self.stats.cap() * RING_SLOT_BYTES, Relaxed);
    }
}

fn ring(lua: &Lua, limits: &LuauLimits, meter: &Rc<Meter>) -> mlua::Result<Function> {
    let used = Arc::new(RingUse::default());
    let meter = Rc::clone(meter);
    let (max_rings, max_cap) = (limits.max_rings, limits.max_ring_cap);
    let max_bytes = limits.memory_limit_bytes;
    lua.create_function(move |_, Count(cap): Count| {
        if cap > max_cap {
            return Err(Error::runtime(format!(
                "ring_capacity_invalid: limit {max_cap}"
            )));
        }
        if used.count.load(Relaxed) >= max_rings
            || used.bytes.load(Relaxed) + cap * RING_SLOT_BYTES > max_bytes
        {
            return Err(Error::runtime(
                "ring_limit_exceeded: create rings once and keep them",
            ));
        }
        let stats = RingStats::new(cap).map_err(Error::runtime)?;
        used.count.fetch_add(1, Relaxed);
        used.bytes.fetch_add(cap * RING_SLOT_BYTES, Relaxed);
        Ok(Ring {
            stats,
            used: Arc::clone(&used),
            meter: Rc::clone(&meter),
        })
    })
}

impl UserData for Ring {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method_mut("push", |_, ring, value: Num| {
            ring.stats.push(value.0).map_err(Error::runtime)
        });
        methods.add_method_mut(
            "push_bar",
            |_, ring, (high, low, close): (Num, Num, Num)| {
                ring.stats
                    .push_bar(high.0, low.0, close.0)
                    .map_err(Error::runtime)
            },
        );
        methods.add_method("len", |_, ring, ()| Ok(ring.stats.len()));
        methods.add_meta_method(MetaMethod::Len, |_, ring, ()| Ok(ring.stats.len()));
        methods.add_method("cap", |_, ring, ()| Ok(ring.stats.cap()));
        methods.add_method("is_full", |_, ring, ()| Ok(ring.stats.is_full()));
        // Position 1 is the oldest value, as in a Luau array.
        methods.add_method("get", |_, ring, Count(position): Count| {
            let index = position
                .checked_sub(1)
                .ok_or_else(|| Error::runtime("ring positions start at 1"))?;
            Ok(ring.stats.get(index))
        });
        methods.add_method("last", |_, ring, ()| Ok(ring.stats.last()));
        methods.add_method("sum", |_, ring, ()| Ok(ring.stats.sum()));
        methods.add_method("mean", |_, ring, ()| Ok(ring.stats.mean()));
        methods.add_method("std", |_, ring, ()| Ok(ring.stats.std()));
        type Walk = fn(&RingStats) -> Option<f64>;
        let walks: [(&str, Walk); 2] = [("min", RingStats::min), ("max", RingStats::max)];
        for (name, f) in walks {
            methods.add_method(name, move |_, ring, ()| {
                charge_walk(&ring.meter, ring.stats.len())?;
                Ok(f(&ring.stats))
            });
        }
        type PeriodWalk = fn(&RingStats, usize) -> Option<f64>;
        let periods: [(&str, PeriodWalk); 3] = [
            ("ema", RingStats::ema),
            ("wilder_rsi", RingStats::wilder_rsi),
            ("atr", RingStats::atr),
        ];
        for (name, f) in periods {
            methods.add_method(name, move |_, ring, Count(period): Count| {
                charge_walk(&ring.meter, ring.stats.len())?;
                Ok(f(&ring.stats, period))
            });
        }
    }
}

// ---- Actions ----

#[derive(Clone, Copy)]
enum Side {
    Buy,
    Sell,
}

/// Copy `spec` into an action for `side`. The pricing inputs become
/// `limit_price_paise` and do not appear in the action.
fn action(lua: &Lua, side: Side, spec: &Table) -> mlua::Result<Table> {
    let (name, rounding) = match side {
        Side::Buy => ("BUY", TickRounding::Up),
        Side::Sell => ("SELL", TickRounding::Down),
    };
    let action = lua.create_table()?;
    spec.for_each(|key: Value, value: Value| {
        if let Some(number) = number(&value) {
            check_finite_f64(number, &key.to_string()?).map_err(Error::runtime)?;
        }
        action.raw_set(key, value)
    })?;
    if !matches!(action.raw_get("side")?, Value::Nil)
        && text(&action.raw_get("side")?).as_deref() != Some(name)
    {
        return Err(Error::runtime(format!("side must be {name} or absent")));
    }
    action.raw_set("side", name)?;

    let reference = take(&action, "reference_paise")?;
    let bps = take(&action, "bps")?;
    let tick = take(&action, "tick_paise")?;
    let mode = take(&action, "rounding")?;
    let priced = match (&reference, &bps, &tick) {
        (Value::Nil, Value::Nil, Value::Nil) if mode.is_nil() => return Ok(action),
        (Value::Nil, ..) | (_, Value::Nil, _) | (.., Value::Nil) => false,
        _ => action.raw_get::<Value>("limit_price_paise")?.is_nil(),
    };
    if !priced {
        return Err(Error::runtime(
            "set reference_paise, bps and tick_paise together, or only limit_price_paise",
        ));
    }
    let field = |value: &Value, label: &str| {
        let number = number(value).ok_or_else(|| {
            Error::runtime(format!(
                "{label} must be a number, got {}",
                value.type_name()
            ))
        })?;
        check_exact_i64(number, label).map_err(Error::runtime)
    };
    let limit = quant::adjust_tick_paise(
        field(&reference, "reference_paise")?,
        Num::from_lua(bps, lua)?.0,
        field(&tick, "tick_paise")?,
        Option::<Rounding>::from_lua(mode, lua)?.map_or(rounding, |mode| mode.0),
    )
    .map_err(Error::runtime)?;
    action.raw_set("limit_price_paise", exact(limit)?)?;
    Ok(action)
}

/// Remove a field and return what it held.
fn take(table: &Table, key: &str) -> mlua::Result<Value> {
    let value = table.raw_get(key)?;
    table.raw_set(key, Value::Nil)?;
    Ok(value)
}
