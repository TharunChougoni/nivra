//! The `obs` a script reads. Its tables live as long as the VM and each call
//! overwrites them, so a call writes only fields and allocates no tables once
//! the pools have grown. Every table stays read-only between writes.

use super::{
    ACTION_ABI, ActionBook, ActionChainRow, ActionCosts, ActionHeld, ActionInstrument,
    ActionObservation, ActionOptionView, ActionProspect, ActionQuote, ActionSizing, ActionSpotBar,
    check_exact_i64, check_finite_f64,
};
use mlua::{Lua, LuaString, Table, Value};
use nivra_core::quant::OptionKind;
use std::collections::HashMap;

const MAX_INTERNED_STRINGS: usize = 512;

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
    rank,
    score,
    features,
    bid_paise,
    ask_paise,
    last_paise,
    bid_units,
    ask_units,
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
    prospects_empty: bool,
    quotes: Table,
    quote_pool: Pool<Table>,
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
            prospects_empty: true,
            quotes: container(lua)?,
            quote_pool: Pool::new(),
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
        let n = &self.names;
        let (pool, strict, strings) = (&mut self.prospect_pool, &self.strict, &mut self.strings);
        rewrite(&self.prospects, |array| {
            array.clear()?;
            for (index, p) in prospects.iter().enumerate() {
                let tables = pool.get(index, || {
                    Ok(ProspectTables {
                        prospect: record(lua, strict)?,
                        features: container(lua)?,
                    })
                })?;
                rewrite(&tables.features, |features| {
                    features.clear()?;
                    p.features
                        .iter()
                        .filter(|(_, value)| value.is_finite())
                        .try_for_each(|(name, value)| features.raw_set(*name, *value))
                })?;
                set_fields(
                    &tables.prospect,
                    [
                        (&n.key, Value::String(intern(strings, lua, p.key)?)),
                        (&n.rank, count(p.rank)?),
                        (&n.score, float(p.score)?),
                        (&n.features, Value::Table(tables.features.clone())),
                    ],
                )?;
                array.raw_set(index + 1, &tables.prospect)?;
            }
            Ok(())
        })?;
        self.prospects_empty = prospects.is_empty();
        Ok(())
    }

    fn quotes(&mut self, lua: &Lua, quotes: &[(&str, ActionQuote)]) -> mlua::Result<()> {
        let n = &self.names;
        let (pool, strict, strings) = (&mut self.quote_pool, &self.strict, &mut self.strings);
        rewrite(&self.quotes, |map| {
            map.clear()?;
            for (index, (key, q)) in quotes.iter().enumerate() {
                let table = pool.get(index, || record(lua, strict))?;
                set_fields(
                    table,
                    [
                        (&n.bid_paise, optional(q.bid_paise)?),
                        (&n.ask_paise, optional(q.ask_paise)?),
                        (&n.last_paise, optional(q.last_paise)?),
                        (&n.bid_units, count(q.bid_units)?),
                        (&n.ask_units, count(q.ask_units)?),
                        (&n.at_ms, int(q.at_ms)?),
                    ],
                )?;
                let key = intern(strings, lua, key)?;
                map.raw_set(key, table)?;
            }
            Ok(())
        })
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
