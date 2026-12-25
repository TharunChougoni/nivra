//! The `obs` a script reads. Its tables live as long as the VM and each call
//! overwrites them, so a call writes only fields and allocates no tables once
//! the pools have grown. Every table stays read-only between writes.

use super::{
    ACTION_ABI, ActionBook, ActionChainRow, ActionCosts, ActionHeld, ActionInstrument,
    ActionObservation, ActionOptionView, ActionProspect, ActionQuote, ActionSizing, ActionSpotBar,
    check_exact_i64, check_finite_f64,
};
use mlua::{Buffer, Function, Lua, LuaString, Table, Value};
use nivra_core::quant::OptionKind;
use std::collections::HashMap;

const MAX_INTERNED_STRINGS: usize = 2048;

/// Fills every pooled quote table (and rebuilds the `quotes` map only when the
/// key set changed) in a single Luau call, avoiding hundreds of per-field
/// `lua_pcall` round-trips per minute under a VM memory limit.
const FILL_QUOTES_LUA: &str = r#"
local readu32 = buffer.readu32
local readf64 = buffer.readf64
local clear = table.clear
local band = bit32.band
return function(map, pool, keys, buf, count, rebuild)
    if rebuild then
        clear(map)
    end
    for i = 1, count do
        local off = (i - 1) * 56
        local flags = readu32(buf, off)
        local q = pool[i]
        q.bid_paise = if band(flags, 1) ~= 0 then readf64(buf, off + 8) else false
        q.ask_paise = if band(flags, 2) ~= 0 then readf64(buf, off + 16) else false
        q.last_paise = if band(flags, 4) ~= 0 then readf64(buf, off + 24) else false
        q.bid_units = readf64(buf, off + 32)
        q.ask_units = readf64(buf, off + 40)
        q.at_ms = readf64(buf, off + 48)
        if rebuild then
            map[keys[i]] = q
        end
    end
end
"#;

/// Fills `prospects` and each prospect's `features` table in a single Luau call.
const FILL_PROSPECTS_LUA: &str = r#"
local readu32 = buffer.readu32
local readf64 = buffer.readf64
local clear = table.clear
return function(arr, pool, fpool, keys, fnames, buf, count, prev_count)
    local off = 0
    for i = 1, count do
        local p = pool[i]
        local f = fpool[i]
        p.key = keys[i]
        p.rank = readf64(buf, off)
        p.score = readf64(buf, off + 8)
        p.features = f
        local fc = readu32(buf, off + 16)
        off += 20
        clear(f)
        for _ = 1, fc do
            local fid = readu32(buf, off)
            local val = readf64(buf, off + 4)
            f[fnames[fid]] = val
            off += 12
        end
        arr[i] = p
    end
    for i = count + 1, prev_count do
        arr[i] = nil
    end
end
"#;

fn intern(
    strings: &mut HashMap<String, LuaString>,
    lua: &Lua,
    text: &str,
) -> mlua::Result<LuaString> {
    if let Some(existing) = strings.get(text) {
        return Ok(existing.clone());
    }
    if strings.len() >= MAX_INTERNED_STRINGS {
        strings.clear();
    }
    let created = lua.create_string(text)?;
    strings.insert(text.to_owned(), created.clone());
    Ok(created)
}

fn int(value: i64) -> mlua::Result<Value> {
    let exact = value as f64;
    check_exact_i64(exact, "observation value")
        .map(|_| Value::Number(exact))
        .map_err(mlua::Error::runtime)
}

fn count(value: u64) -> mlua::Result<Value> {
    int(i64::try_from(value).unwrap_or(i64::MAX))
}

/// `false` stands for an absent value, so reading one is never a typo.
fn optional(value: Option<i64>) -> mlua::Result<Value> {
    value.map_or(Ok(Value::Boolean(false)), int)
}

fn optional_float(value: Option<f64>) -> mlua::Result<Value> {
    match value {
        Some(v) if v.is_finite() => Ok(Value::Number(v)),
        _ => Ok(Value::Boolean(false)),
    }
}

fn float(value: f64) -> mlua::Result<Value> {
    check_finite_f64(value, "observation value")
        .map(Value::Number)
        .map_err(mlua::Error::runtime)
}

/// Unfreeze a table for `write` and freeze it again, even when `write` fails.
fn rewrite(table: &Table, write: impl FnOnce(&Table) -> mlua::Result<()>) -> mlua::Result<()> {
    table.set_readonly(false);
    let written = write(table);
    table.set_readonly(true);
    written
}

/// Overwrite every field of a record.
fn set_fields<const N: usize>(table: &Table, fields: [(&LuaString, Value); N]) -> mlua::Result<()> {
    rewrite(table, |table| {
        fields
            .into_iter()
            .try_for_each(|(name, value)| table.raw_set(name, value))
    })
}

/// A record: reading a field it does not have is an error.
fn record(lua: &Lua, strict: &Table) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    table.set_metatable(Some(strict.clone()))?;
    table.set_readonly(true);
    Ok(table)
}

/// A map or an array: reading a key it does not have reads `nil`.
fn container(lua: &Lua) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    table.set_readonly(true);
    Ok(table)
}

macro_rules! names {
    ($($name:ident),* $(,)?) => {
        /// Field names, interned once per VM.
        struct Names {
            $($name: LuaString,)*
        }

        impl Names {
            fn new(lua: &Lua) -> mlua::Result<Self> {
                Ok(Self {
                    $($name: lua.create_string(stringify!($name))?,)*
                })
            }
        }
    };
}

names!(
    abi,
    at_ms,
    params,
    prospects,
    quotes,
    positions,
    instruments,
    book,
    options,
    sizing,
    costs,
    key,
    bid_paise,
    ask_paise,
    units,
    entry_paise,
    mark_paise,
    marked_at_ms,
    exit_intent,
    target_paise,
    stop_paise,
    time_ms,
    tick_paise,
    lot_size,
    sleeve,
    equity_paise,
    cash_paise,
    open_positions,
    max_positions,
    realised_today_paise,
    drawdown_bps,
    underlying_key,
    spot_paise,
    spot_age_ms,
    expiry,
    days_to_expiry,
    expiry_day,
    atm_strike_paise,
    open_minute,
    entries_today,
    last_exit_at_ms,
    spot_bars,
    rows,
    minute,
    open_paise,
    high_paise,
    low_paise,
    close_paise,
    instrument_key,
    option,
    strike_paise,
    offset,
    spread_ticks,
    depth_lots,
    quote_age_ms,
    open_interest,
    lot_cash_paise,
    affordable_lots,
    round_trip_cost_bps,
    risk_per_trade_bps,
    max_position_bps,
    slippage_bps,
    brokerage_bps,
    exchange_bps,
    sebi_bps,
    stamp_duty_buy_bps,
    gst_bps,
    buy_bps,
    sell_bps,
    atm_iv,
    iv_skew,
    rv_20d,
    iv_rv_ratio,
    pcr_oi,
    pcr_depth,
    prior_close_paise,
    prior_high_paise,
    prior_low_paise,
    overnight_gap_bps,
);

/// Tables kept for reuse, one per entry of a map or an array. The `n`th entry
/// of every call gets the same table.
struct Pool<T> {
    items: Vec<T>,
}

impl<T> Pool<T> {
    fn new() -> Self {
        Self { items: Vec::new() }
    }

    fn get(&mut self, index: usize, mut make: impl FnMut() -> mlua::Result<T>) -> mlua::Result<&T> {
        while index >= self.items.len() {
            self.items.push(make()?);
        }
        Ok(&self.items[index])
    }
}

/// A position's record and its `exit_intent` record.
struct HeldTables {
    held: Table,
    exit: Table,
}

/// A prospect's record and its `features` map.
struct ProspectTables {
    prospect: Table,
    features: Table,
}

/// The tables of `obs`, and what the last call wrote to the ones a call may
/// leave alone.
pub(super) struct Input {
    names: Names,
    abi: LuaString,
    call: LuaString,
    put: LuaString,
    strings: HashMap<String, LuaString>,
    strict: Table,
    obs: Table,
    options_shown: Option<bool>,
    prospects: Table,
    prospect_pool: Pool<ProspectTables>,
    prospect_pool_lua: Table,
    features_pool_lua: Table,
    prospect_keys_lua: Table,
    prospect_keys_shown: Vec<String>,
    prospects_prev_len: usize,
    prospects_empty: bool,
    feat_names_lua: Table,
    feat_name_ids: HashMap<String, u32>,
    fill_prospects_fn: Function,
    prospect_buf: Option<Buffer>,
    prospect_bytes: Vec<u8>,
    quotes: Table,
    quote_pool: Pool<Table>,
    quote_pool_lua: Table,
    quote_keys_lua: Table,
    quote_keys_shown: Vec<String>,
    fill_quotes_fn: Function,
    quote_buf: Option<Buffer>,
    quote_bytes: Vec<u8>,
    positions: Table,
    held_pool: Pool<HeldTables>,
    positions_empty: bool,
    instruments: Table,
    instrument_pool: Pool<Table>,
    /// What `instruments` holds, as `(key, tick_paise, lot_size)`.
    instruments_shown: Vec<(String, i64, u64)>,
    book: Table,
    book_shown: Option<ActionBook>,
    sizing: Table,
    sizing_shown: Option<ActionSizing>,
    costs: Table,
    costs_shown: Option<ActionCosts>,
    options: Table,
    spot_bars: Table,
    bar_pool: Pool<Table>,
    /// What `spot_bars` holds, so a call writes only the bars that changed.
    bars_shown: Vec<ActionSpotBar>,
    rows: Table,
    row_pool: Pool<Table>,
}

impl Input {
    pub(super) fn new(lua: &Lua, strict: &Table, params: &Table) -> mlua::Result<Self> {
        let fill_quotes_fn: Function = lua
            .load(FILL_QUOTES_LUA)
            .set_name("=nivra_action_fill_quotes")
            .eval()?;
        let fill_prospects_fn: Function = lua
            .load(FILL_PROSPECTS_LUA)
            .set_name("=nivra_action_fill_prospects")
            .eval()?;
        let input = Self {
            names: Names::new(lua)?,
            abi: lua.create_string(ACTION_ABI)?,
            call: lua.create_string("CE")?,
            put: lua.create_string("PE")?,
            strings: HashMap::new(),
            strict: strict.clone(),
            obs: record(lua, strict)?,
            options_shown: None,
            prospects: container(lua)?,
            prospect_pool: Pool::new(),
            prospect_pool_lua: lua.create_table()?,
            features_pool_lua: lua.create_table()?,
            prospect_keys_lua: lua.create_table()?,
            prospect_keys_shown: Vec::new(),
            prospects_prev_len: 0,
            prospects_empty: true,
            feat_names_lua: lua.create_table()?,
            feat_name_ids: HashMap::new(),
            fill_prospects_fn,
            prospect_buf: None,
            prospect_bytes: Vec::new(),
            quotes: container(lua)?,
            quote_pool: Pool::new(),
            quote_pool_lua: lua.create_table()?,
            quote_keys_lua: lua.create_table()?,
            quote_keys_shown: Vec::new(),
            fill_quotes_fn,
            quote_buf: None,
            quote_bytes: Vec::new(),
            positions: container(lua)?,
            held_pool: Pool::new(),
            positions_empty: true,
            instruments: container(lua)?,
            instrument_pool: Pool::new(),
            instruments_shown: Vec::new(),
            book: record(lua, strict)?,
            book_shown: None,
            sizing: record(lua, strict)?,
            sizing_shown: None,
            costs: record(lua, strict)?,
            costs_shown: None,
            options: record(lua, strict)?,
            spot_bars: container(lua)?,
            bar_pool: Pool::new(),
            bars_shown: Vec::new(),
            rows: container(lua)?,
            row_pool: Pool::new(),
        };
        let n = &input.names;
        set_fields(
            &input.obs,
            [
                (&n.abi, Value::String(input.abi.clone())),
                (&n.params, Value::Table(params.clone())),
                (&n.prospects, Value::Table(input.prospects.clone())),
                (&n.quotes, Value::Table(input.quotes.clone())),
                (&n.positions, Value::Table(input.positions.clone())),
                (&n.instruments, Value::Table(input.instruments.clone())),
                (&n.book, Value::Table(input.book.clone())),
                (&n.sizing, Value::Table(input.sizing.clone())),
                (&n.costs, Value::Table(input.costs.clone())),
            ],
        )?;
        set_fields(
            &input.options,
            [
                (&n.spot_bars, Value::Table(input.spot_bars.clone())),
                (&n.rows, Value::Table(input.rows.clone())),
            ],
        )?;
        Ok(input)
    }

    /// Write one observation into `obs` and return it. After an error some
    /// tables hold part of it, so drop this `Input`.
    pub(super) fn fill(&mut self, lua: &Lua, obs: &ActionObservation<'_>) -> mlua::Result<Table> {
        self.prospects(lua, &obs.prospects)?;
        self.quotes(lua, &obs.quotes)?;
        self.positions(lua, &obs.positions)?;
        self.instruments(lua, &obs.instruments)?;
        self.book(lua, &obs.book)?;
        self.sizing(&obs.sizing)?;
        self.costs(&obs.costs)?;
        let has_options = obs.options.is_some();
        let options = match &obs.options {
            Some(view) => {
                self.option_view(lua, view)?;
                Value::Table(self.options.clone())
            }
            None => Value::Boolean(false),
        };
        let n = &self.names;
        if self.options_shown == Some(has_options) {
            set_fields(&self.obs, [(&n.at_ms, int(obs.at_ms)?)])?;
        } else {
            self.options_shown = None;
            set_fields(
                &self.obs,
                [(&n.at_ms, int(obs.at_ms)?), (&n.options, options)],
            )?;
            self.options_shown = Some(has_options);
        }
        Ok(self.obs.clone())
    }

    fn prospects(&mut self, lua: &Lua, prospects: &[ActionProspect<'_>]) -> mlua::Result<()> {
        if prospects.is_empty() && self.prospects_empty {
            return Ok(());
        }
        self.prospects_empty = false;
        let count = prospects.len();
        while self.prospect_pool.items.len() < count {
            let idx = self.prospect_pool.items.len();
            let tables = ProspectTables {
                prospect: record(lua, &self.strict)?,
                features: container(lua)?,
            };
            self.prospect_pool_lua.raw_set(idx + 1, &tables.prospect)?;
            self.features_pool_lua.raw_set(idx + 1, &tables.features)?;
            self.prospect_pool.items.push(tables);
        }
        let keys_same = self.prospect_keys_shown.len() == count
            && self
                .prospect_keys_shown
                .iter()
                .zip(prospects)
                .all(|(shown, p)| shown == p.key);
        if !keys_same {
            self.prospect_keys_shown.clear();
            for (i, p) in prospects.iter().enumerate() {
                let s = intern(&mut self.strings, lua, p.key)?;
                self.prospect_keys_lua.raw_set(i + 1, s)?;
                self.prospect_keys_shown.push(p.key.to_owned());
            }
        }
        self.prospect_bytes.clear();
        for p in prospects {
            let rank = i64::try_from(p.rank).unwrap_or(i64::MAX) as f64;
            check_exact_i64(rank, "observation value").map_err(mlua::Error::runtime)?;
            check_finite_f64(p.score, "observation value").map_err(mlua::Error::runtime)?;
            self.prospect_bytes.extend_from_slice(&rank.to_le_bytes());
            self.prospect_bytes
                .extend_from_slice(&p.score.to_le_bytes());
            let count_pos = self.prospect_bytes.len();
            self.prospect_bytes.extend_from_slice(&0u32.to_le_bytes());
            let mut fc = 0u32;
            for &(name, value) in &p.features {
                if !value.is_finite() {
                    continue;
                }
                let fid = if let Some(&id) = self.feat_name_ids.get(name) {
                    id
                } else {
                    let id = (self.feat_name_ids.len() + 1) as u32;
                    let s = intern(&mut self.strings, lua, name)?;
                    self.feat_names_lua.raw_set(id, s)?;
                    self.feat_name_ids.insert(name.to_owned(), id);
                    id
                };
                self.prospect_bytes.extend_from_slice(&fid.to_le_bytes());
                self.prospect_bytes.extend_from_slice(&value.to_le_bytes());
                fc += 1;
            }
            self.prospect_bytes[count_pos..count_pos + 4].copy_from_slice(&fc.to_le_bytes());
        }
        let buf = match &self.prospect_buf {
            Some(b) if b.len() >= self.prospect_bytes.len() => b,
            _ => self
                .prospect_buf
                .insert(lua.create_buffer_with_capacity(self.prospect_bytes.len().max(64))?),
        };
        if !self.prospect_bytes.is_empty() {
            buf.write_bytes(0, &self.prospect_bytes);
        }
        self.prospects.set_readonly(false);
        for item in &self.prospect_pool.items[..count] {
            item.prospect.set_readonly(false);
            item.features.set_readonly(false);
        }
        let res = self.fill_prospects_fn.call::<()>((
            &self.prospects,
            &self.prospect_pool_lua,
            &self.features_pool_lua,
            &self.prospect_keys_lua,
            &self.feat_names_lua,
            buf,
            count,
            self.prospects_prev_len,
        ));
        for item in &self.prospect_pool.items[..count] {
            item.features.set_readonly(true);
            item.prospect.set_readonly(true);
        }
        self.prospects.set_readonly(true);
        res?;
        self.prospects_prev_len = count;
        self.prospects_empty = count == 0;
        Ok(())
    }

    fn quotes(&mut self, lua: &Lua, quotes: &[(&str, ActionQuote)]) -> mlua::Result<()> {
        let count = quotes.len();
        while self.quote_pool.items.len() < count {
            let idx = self.quote_pool.items.len();
            let table = record(lua, &self.strict)?;
            self.quote_pool_lua.raw_set(idx + 1, &table)?;
            self.quote_pool.items.push(table);
        }
        let keys_same = self.quote_keys_shown.len() == count
            && self
                .quote_keys_shown
                .iter()
                .zip(quotes)
                .all(|(shown, (k, _))| shown == *k);
        if !keys_same {
            self.quote_keys_shown.clear();
            for (i, (key, _)) in quotes.iter().enumerate() {
                let s = intern(&mut self.strings, lua, key)?;
                self.quote_keys_lua.raw_set(i + 1, s)?;
                self.quote_keys_shown.push((*key).to_owned());
            }
        }
        self.quote_bytes.clear();
        self.quote_bytes.reserve(count * 56);
        let opt_val = |v: Option<i64>| -> mlua::Result<(bool, f64)> {
            match v {
                Some(n) => {
                    let f = n as f64;
                    check_exact_i64(f, "observation value").map_err(mlua::Error::runtime)?;
                    Ok((true, f))
                }
                None => Ok((false, 0.0)),
            }
        };
        let exact_u64 = |v: u64| -> mlua::Result<f64> {
            let f = i64::try_from(v).unwrap_or(i64::MAX) as f64;
            check_exact_i64(f, "observation value").map_err(mlua::Error::runtime)?;
            Ok(f)
        };
        for (_, q) in quotes {
            let (has_bid, bid) = opt_val(q.bid_paise)?;
            let (has_ask, ask) = opt_val(q.ask_paise)?;
            let (has_last, last) = opt_val(q.last_paise)?;
            let bid_u = exact_u64(q.bid_units)?;
            let ask_u = exact_u64(q.ask_units)?;
            let at = q.at_ms as f64;
            check_exact_i64(at, "observation value").map_err(mlua::Error::runtime)?;
            let flags: u32 =
                u32::from(has_bid) | (u32::from(has_ask) << 1) | (u32::from(has_last) << 2);
            self.quote_bytes.extend_from_slice(&flags.to_le_bytes());
            self.quote_bytes.extend_from_slice(&0u32.to_le_bytes());
            self.quote_bytes.extend_from_slice(&bid.to_le_bytes());
            self.quote_bytes.extend_from_slice(&ask.to_le_bytes());
            self.quote_bytes.extend_from_slice(&last.to_le_bytes());
            self.quote_bytes.extend_from_slice(&bid_u.to_le_bytes());
            self.quote_bytes.extend_from_slice(&ask_u.to_le_bytes());
            self.quote_bytes.extend_from_slice(&at.to_le_bytes());
        }
        let buf = match &self.quote_buf {
            Some(b) if b.len() >= self.quote_bytes.len() => b,
            _ => self
                .quote_buf
                .insert(lua.create_buffer_with_capacity(self.quote_bytes.len().max(64))?),
        };
        if !self.quote_bytes.is_empty() {
            buf.write_bytes(0, &self.quote_bytes);
        }
        let rebuild = !keys_same;
        if rebuild {
            self.quotes.set_readonly(false);
        }
        for table in &self.quote_pool.items[..count] {
            table.set_readonly(false);
        }
        let res = self.fill_quotes_fn.call::<()>((
            &self.quotes,
            &self.quote_pool_lua,
            &self.quote_keys_lua,
            buf,
            count,
            rebuild,
        ));
        for table in &self.quote_pool.items[..count] {
            table.set_readonly(true);
        }
        if rebuild {
            self.quotes.set_readonly(true);
        }
        if res.is_err() {
            self.quote_keys_shown.clear();
        }
        res
    }

    fn positions(&mut self, lua: &Lua, positions: &[(&str, ActionHeld)]) -> mlua::Result<()> {
        if positions.is_empty() && self.positions_empty {
            return Ok(());
        }
        self.positions_empty = false;
        let n = &self.names;
        let (pool, strict, strings) = (&mut self.held_pool, &self.strict, &mut self.strings);
        rewrite(&self.positions, |map| {
            map.clear()?;
            for (index, (key, held)) in positions.iter().enumerate() {
                let tables = pool.get(index, || {
                    Ok(HeldTables {
                        held: record(lua, strict)?,
                        exit: record(lua, strict)?,
                    })
                })?;
                let exit = &held.exit_intent;
                set_fields(
                    &tables.exit,
                    [
                        (&n.target_paise, optional(exit.target_paise)?),
                        (&n.stop_paise, optional(exit.stop_paise)?),
                        (&n.time_ms, optional(exit.time_ms)?),
                    ],
                )?;
                set_fields(
                    &tables.held,
                    [
                        (&n.units, count(held.units)?),
                        (&n.entry_paise, int(held.entry_paise)?),
                        (&n.mark_paise, int(held.mark_paise)?),
                        (&n.marked_at_ms, int(held.marked_at_ms)?),
                        (&n.exit_intent, Value::Table(tables.exit.clone())),
                    ],
                )?;
                let key = intern(strings, lua, key)?;
                map.raw_set(key, &tables.held)?;
            }
            Ok(())
        })?;
        self.positions_empty = positions.is_empty();
        Ok(())
    }

    /// The instruments rarely change between calls, so an unchanged set
    /// writes nothing.
    fn instruments(&mut self, lua: &Lua, instruments: &[ActionInstrument<'_>]) -> mlua::Result<()> {
        let unchanged = self.instruments_shown.len() == instruments.len()
            && self
                .instruments_shown
                .iter()
                .zip(instruments)
                .all(|((key, tick, lot), i)| {
                    key == i.key && *tick == i.tick_paise && *lot == i.lot_size
                });
        if unchanged {
            return Ok(());
        }
        // Forget the old set first, so a failed write is never skipped.
        self.instruments_shown.clear();
        let n = &self.names;
        let (pool, strict, strings) = (&mut self.instrument_pool, &self.strict, &mut self.strings);
        rewrite(&self.instruments, |map| {
            map.clear()?;
            for (index, i) in instruments.iter().enumerate() {
                let table = pool.get(index, || record(lua, strict))?;
                let key = intern(strings, lua, i.key)?;
                set_fields(
                    table,
                    [
                        (&n.key, Value::String(key.clone())),
                        (&n.tick_paise, int(i.tick_paise)?),
                        (&n.lot_size, count(i.lot_size)?),
                    ],
                )?;
                map.raw_set(key, table)?;
            }
            Ok(())
        })?;
        self.instruments_shown.extend(
            instruments
                .iter()
                .map(|i| (i.key.to_owned(), i.tick_paise, i.lot_size)),
        );
        Ok(())
    }

    fn book(&mut self, lua: &Lua, book: &ActionBook) -> mlua::Result<()> {
        if self.book_shown == Some(*book) {
            return Ok(());
        }
        self.book_shown = None;
        let sleeve = intern(&mut self.strings, lua, book.sleeve.as_str())?;
        let n = &self.names;
        set_fields(
            &self.book,
            [
                (&n.sleeve, Value::String(sleeve)),
                (&n.equity_paise, int(book.equity_paise)?),
                (&n.cash_paise, int(book.cash_paise)?),
                (&n.open_positions, count(book.open_positions)?),
                (&n.max_positions, count(book.max_positions)?),
                (&n.realised_today_paise, int(book.realised_today_paise)?),
                (&n.drawdown_bps, count(book.drawdown_bps)?),
            ],
        )?;
        self.book_shown = Some(*book);
        Ok(())
    }

    fn sizing(&mut self, sizing: &ActionSizing) -> mlua::Result<()> {
        if self.sizing_shown == Some(*sizing) {
            return Ok(());
        }
        self.sizing_shown = None;
        let n = &self.names;
        set_fields(
            &self.sizing,
            [
                (&n.risk_per_trade_bps, count(sizing.risk_per_trade_bps)?),
                (&n.max_position_bps, count(sizing.max_position_bps)?),
                (&n.max_positions, count(sizing.max_positions)?),
            ],
        )?;
        self.sizing_shown = Some(*sizing);
        Ok(())
    }

    fn costs(&mut self, costs: &ActionCosts) -> mlua::Result<()> {
        if self.costs_shown == Some(*costs) {
            return Ok(());
        }
        self.costs_shown = None;
        let n = &self.names;
        set_fields(
            &self.costs,
            [
                (&n.slippage_bps, float(costs.slippage_bps)?),
                (&n.brokerage_bps, float(costs.brokerage_bps)?),
                (&n.exchange_bps, float(costs.exchange_bps)?),
                (&n.sebi_bps, float(costs.sebi_bps)?),
                (&n.stamp_duty_buy_bps, float(costs.stamp_duty_buy_bps)?),
                (&n.gst_bps, float(costs.gst_bps)?),
                (&n.buy_bps, float(costs.buy_bps)?),
                (&n.sell_bps, float(costs.sell_bps)?),
            ],
        )?;
        self.costs_shown = Some(*costs);
        Ok(())
    }

    fn option_view(&mut self, lua: &Lua, view: &ActionOptionView<'_>) -> mlua::Result<()> {
        self.spot_bars(lua, &view.spot_bars)?;
        self.rows(lua, &view.rows)?;
        let underlying_key = intern(&mut self.strings, lua, view.underlying_key)?;
        let expiry = intern(&mut self.strings, lua, &view.expiry)?;
        let n = &self.names;
        let r = &view.regime;
        set_fields(
            &self.options,
            [
                (&n.underlying_key, Value::String(underlying_key)),
                (&n.spot_paise, int(view.spot_paise)?),
                (&n.spot_age_ms, int(view.spot_age_ms)?),
                (&n.expiry, Value::String(expiry)),
                (&n.days_to_expiry, int(view.days_to_expiry)?),
                (&n.expiry_day, Value::Boolean(view.expiry_day)),
                (&n.atm_strike_paise, int(view.atm_strike_paise)?),
                (&n.open_minute, int(view.open_minute)?),
                (&n.entries_today, count(view.entries_today)?),
                (&n.last_exit_at_ms, optional(view.last_exit_at_ms)?),
                (&n.atm_iv, optional_float(r.atm_iv)?),
                (&n.iv_skew, optional_float(r.iv_skew)?),
                (&n.rv_20d, optional_float(r.rv_20d)?),
                (&n.iv_rv_ratio, optional_float(r.iv_rv_ratio)?),
                (&n.pcr_oi, optional_float(r.pcr_oi)?),
                (&n.pcr_depth, optional_float(r.pcr_depth)?),
                (&n.prior_close_paise, optional(r.prior_close_paise)?),
                (&n.prior_high_paise, optional(r.prior_high_paise)?),
                (&n.prior_low_paise, optional(r.prior_low_paise)?),
                (&n.overnight_gap_bps, optional_float(r.overnight_gap_bps)?),
            ],
        )
    }

    /// A session's bars grow by one a minute, so a call writes only the bars
    /// after the ones the last call already wrote.
    fn spot_bars(&mut self, lua: &Lua, bars: &[ActionSpotBar]) -> mlua::Result<()> {
        let shown = self.bars_shown.len();
        let same = if bars.len() >= shown && bars[..shown] == self.bars_shown[..] {
            shown
        } else {
            self.bars_shown
                .iter()
                .zip(bars)
                .take_while(|(shown, bar)| shown == bar)
                .count()
        };
        if same == bars.len() && shown == bars.len() {
            return Ok(());
        }
        // Forget the bars about to change first, so a failed write is never
        // skipped.
        self.bars_shown.truncate(same);
        let n = &self.names;
        let (pool, strict) = (&mut self.bar_pool, &self.strict);
        rewrite(&self.spot_bars, |array| {
            for (index, bar) in bars.iter().enumerate().skip(same) {
                let table = pool.get(index, || record(lua, strict))?;
                set_fields(
                    table,
                    [
                        (&n.minute, int(bar.minute)?),
                        (&n.open_paise, int(bar.open_paise)?),
                        (&n.high_paise, int(bar.high_paise)?),
                        (&n.low_paise, int(bar.low_paise)?),
                        (&n.close_paise, int(bar.close_paise)?),
                    ],
                )?;
                array.raw_set(index + 1, table)?;
            }
            (bars.len()..shown).try_for_each(|index| array.raw_set(index + 1, Value::Nil))
        })?;
        self.bars_shown.extend_from_slice(&bars[same..]);
        Ok(())
    }

    fn rows(&mut self, lua: &Lua, rows: &[ActionChainRow<'_>]) -> mlua::Result<()> {
        let n = &self.names;
        let (pool, strict, strings) = (&mut self.row_pool, &self.strict, &mut self.strings);
        let (call, put) = (&self.call, &self.put);
        rewrite(&self.rows, |array| {
            let shown = array.raw_len();
            for (index, row) in rows.iter().enumerate() {
                let table = pool.get(index, || record(lua, strict))?;
                let option = match row.option {
                    OptionKind::Call => call,
                    OptionKind::Put => put,
                };
                let instrument_key = intern(strings, lua, row.instrument_key)?;
                set_fields(
                    table,
                    [
                        (&n.instrument_key, Value::String(instrument_key)),
                        (&n.option, Value::String(option.clone())),
                        (&n.strike_paise, int(row.strike_paise)?),
                        (&n.offset, int(row.offset)?),
                        (&n.lot_size, count(row.lot_size)?),
                        (&n.bid_paise, int(row.bid_paise)?),
                        (&n.ask_paise, int(row.ask_paise)?),
                        (&n.spread_ticks, count(row.spread_ticks)?),
                        (&n.depth_lots, count(row.depth_lots)?),
                        (&n.quote_age_ms, int(row.quote_age_ms)?),
                        (
                            &n.open_interest,
                            row.open_interest.map_or(Ok(Value::Boolean(false)), count)?,
                        ),
                        (&n.lot_cash_paise, int(row.lot_cash_paise)?),
                        (&n.affordable_lots, count(row.affordable_lots)?),
                        (&n.round_trip_cost_bps, float(row.round_trip_cost_bps)?),
                    ],
                )?;
                array.raw_set(index + 1, table)?;
            }
            (rows.len()..shown).try_for_each(|index| array.raw_set(index + 1, Value::Nil))
        })
    }
}
