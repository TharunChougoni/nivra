---
name: strategy-abi
description: How to write Nivra Luau scripts for strategy_actions_luau_v1, archive_bars_luau_v1, and ranker_luau_v1 (schemas, nivra.* helpers, Luau pitfalls, strategy-check verification, and acceptance bars).
---

# Nivra Luau Strategy & Ranker ABIs

Your research shell (`bash`) has network access and any packages you install for data exploration. Submitted strategies and rankers have neither: they execute in an embedded, deterministic Luau VM (`mlua`) with no files, no network, no clock, and no randomness. Keep submitted scripts self-contained and pass calibrated constants via params.

## Sandbox Rules & Luau Pitfalls

Available standard libraries: `table`, `string`, `math`, `utf8`, `bit32`, `buffer`, `vector`, plus the frozen `nivra` global table.
Removed/unavailable: `os`, `io`, `package`, `require`, `dofile`, `loadfile`, `loadstring`, `print`, `debug`, `collectgarbage`, `gcinfo`, `getfenv`, `setfenv`, `newproxy`, `math.random`, `math.randomseed`.
Limits: source <= 256 KiB; heap 16 MiB (action/ranker) or 128 MiB (bar); bounded instruction ticks and wall deadline per call.

Watch out for these Luau traps:
- **1-based arrays**: indices start at `1` (`obs.prospects[1]`, `bars.id[1]`, `ring:get(1)` is oldest). Returned arrays must be gapless `1..n`.
- **`0` and `""` are truthy**: only `false` and `nil` are falsy. Never write `if x then` to check whether a number is non-zero or a string is non-empty — write `if x ~= 0 then` or `if x > 0 then`.
- **Strict read-only `__index`**: host record tables (`obs`, `obs.book`, `obs.sizing`, `obs.costs`, `obs.params`, `obs.options`, `bars`, `execution`, `nivra`, `snapshot`) are frozen with a strict metatable that throws `unknown field: <name>` on any unknown key typo, and writes fail. Use `rawget(params, "opt_key")` for optional params and `table.clone(t)` if you need a mutable copy.
- **`false` vs `nil` for optional fields**: in strict record tables, absent optional values are `false` (not `nil`) so reading them never throws an unknown-field error (e.g., `q.bid_paise`, `obs.options`, `execution`, `bars.open_paise`). Check `if q.bid_paise then` or `if q.bid_paise ~= false then`. In dynamic maps (`obs.quotes`, `obs.positions`, `obs.instruments`, `prospect.features`, `execution.held`, `execution.entry_paise`), missing keys return `nil`.
- **`pairs()` order is unspecified**: never rely on `pairs()` order when choosing or breaking ties. Always iterate with `for _, k in ipairs(nivra.sorted_keys(t)) do` (numbers ascending, then strings by byte).
- **`table.sort` is unstable**: always provide a deterministic tie-breaker (e.g., `if a.score ~= b.score then return a.score > b.score end; return a.key < b.key`).
- **Whole paise and epoch ms**: all `_paise` values and `_ms` timestamps must be finite whole numbers (exact up to `2^53`). Never emit `NaN` or `Infinity`. Note that `prospect.features` values are floats in rupees/ratios unless named otherwise.

## `nivra.*` Helpers

- **Prices**:
  - `nivra.adjust_tick_paise(price_paise, bps, tick_paise, mode)` — shift by `bps` and round to `tick_paise` (`mode`: `"down"`, `"up"`, or `"nearest"`).
  - `nivra.round_tick_paise(price_paise, tick_paise, mode)` — round `price_paise` to `tick_paise`.
  - `nivra.bps_diff(a, b)` — basis-point difference.
- **IST Time**:
  - `nivra.ist_minute(at_ms)` — IST minute since midnight (`555` = 09:15, `929` = 15:29).
  - `nivra.ist_day(at_ms)` — IST day index.
  - `nivra.ist_cutoff_ms(at_ms, hour, minute)` — epoch ms for `hour:minute` IST on `at_ms`'s day (or `nil`).
- **Determinism**:
  - `nivra.sorted_keys(t)` — returns a 1-based array of keys (numbers ascending, then strings by byte).
- **Math (`nivra.math`)**: `log1p(x)`, `expm1(x)`, `erf(x)`, `norm_cdf(x)`, `hypot(x, y)`, `norm_inv(p)`.
- **Options (`nivra.options`)** (`kind`: `"call"`, `"put"`, `"CE"`, or `"PE"`):
  - `bs_price(kind, spot, strike, t, rate, vol)`
  - `bs_iv(kind, price, spot, strike, t, rate)` -> number or `nil`
  - `bs_greeks(kind, spot, strike, t, rate, vol)` -> `{ delta, gamma, theta, vega }` or `nil`
- **Stats (`nivra.stats`)** (1-based numeric arrays up to 65,536 elements; undefined returns `nil`):
  - `mean(xs)`, `median(xs)`, `mad(xs)`, `var(xs, ddof?)`, `std(xs, ddof?)`, `quantile(xs, q)`, `zscore(x, xs)`, `corr(xs, ys)`, `ols(xs, ys)` -> `{ slope, intercept, r2 }` or `nil`.
- **Rolling windows (`nivra.ring(cap)`)** (`cap <= 2048`; max 4,096 rings for action, 32,768 for bars — allocate once and reuse):
  - Mutators: `:push(val)`, `:push_bar(high, low, close)`
  - Queries: `:len()` (or `#ring`), `:cap()`, `:is_full()`, `:get(pos)` (1 = oldest), `:last()`, `:sum()`, `:mean()`, `:std()`, `:min()`, `:max()`, `:ema(period)`, `:wilder_rsi(period)`, `:atr(period)`.
- **Action builders**:
  - `nivra.buy(spec)` / `nivra.sell(spec)` — copies `spec`, sets `side = "BUY"` / `"SELL"`, and optionally converts `{ reference_paise, bps, tick_paise, rounding? }` into `limit_price_paise` (default rounding: `"up"` for buy, `"down"` for sell).

---

## 1. Action Strategies (`strategy_actions_luau_v1`)

Define required `function on_observation(obs)` and optional `function on_start(params)`. Script globals persist across calls in the same VM.

### Observation Schema (`obs`)

- `obs.abi`: `"strategy_actions_luau_v1"`
- `obs.at_ms`: integer epoch ms of this scan
- `obs.params`: frozen strict params table
- `obs.prospects`: 1-based array of `{ key, rank, score, features }` (best first; `features` is a read-only map of finite numbers by `snake_case` name, missing keys read `nil`)
- `obs.quotes`: map by instrument key -> `{ bid_paise, ask_paise, last_paise, bid_units, ask_units, at_ms }` (`bid_paise`/`ask_paise`/`last_paise` are integer paise or `false` when absent)
- `obs.positions`: map by instrument key -> `{ units, entry_paise, mark_paise, marked_at_ms, exit_intent = { target_paise, stop_paise, time_ms } }` (absent exit fields are `false`)
- `obs.instruments`: map by instrument key -> `{ key, tick_paise, lot_size }` (only trade keys present here)
- `obs.book`: `{ sleeve, equity_paise, cash_paise, open_positions, max_positions, realised_today_paise, drawdown_bps }`
- `obs.options`: `false` for cash strategies, or option view `{ underlying_key, spot_paise, spot_age_ms, expiry, days_to_expiry, expiry_day, atm_strike_paise, open_minute, entries_today, last_exit_at_ms, spot_bars, rows }`:
  - `spot_bars[i]`: `{ minute, open_paise, high_paise, low_paise, close_paise }`
  - `rows[i]`: `{ instrument_key, option ("CE"|"PE"), strike_paise, offset, lot_size, bid_paise, ask_paise, spread_ticks, depth_lots, quote_age_ms, open_interest (count or false), lot_cash_paise, affordable_lots, round_trip_cost_bps }`
- `obs.sizing`: `{ risk_per_trade_bps, max_position_bps, max_positions }`
- `obs.costs`: `{ slippage_bps, brokerage_bps, exchange_bps, sebi_bps, stamp_duty_buy_bps, gst_bps, buy_bps, sell_bps }`

### Action Return Shape

Return a 1-based array of at most 32 action tables (or `{ actions = { ... } }`). Unknown fields are rejected.

Allowed fields: `instrument_key`, `side`, `limit_price_paise`, `max_price_paise`, `min_price_paise`, `units`, `conviction`, `rationale`, `exit_intent = { target_paise, stop_paise, time_ms }`.

- **`buy`**: omit `units` (setting `units` on a buy is refused with `action_strategy_buy_units`; the runtime sizes buys from `obs.sizing`). Set `max_price_paise` (or `limit_price_paise`, not both), aligned to `tick_paise` with slippage headroom above `ask_paise`. Provide `exit_intent` with `stop_paise` below price (`stop_paise < bid_paise`), `target_paise > max_price_paise` (clearing round-trip `obs.costs`), and `time_ms > obs.at_ms` (or `nil`/`false`). Optional `conviction` in `(0, 1]` scales risk budget.
- **`sell`**: set `units` (positive integer <= held `units`), `min_price_paise` (or `limit_price_paise`, at or below `bid_paise`), and `rationale`. `exit_intent` may be omitted.
- **`revise_exit`**: on a held key only; omit price and `units`; provide a non-empty `exit_intent`.

### Example (`strategy_actions_luau_v1`)

```lua
function on_observation(obs)
    local p = obs.params
    local at = obs.at_ms
    local actions = {}
    if nivra.ist_minute(at) >= p.last_entry_minute then
        return actions
    end
    local slots = obs.book.max_positions - obs.book.open_positions
    if slots <= 0 then
        return actions
    end

    local picks = {}
    for i = 1, #obs.prospects do
        local pr = obs.prospects[i]
        local key = pr.key
        local q = obs.quotes[key]
        local inst = obs.instruments[key]
        if obs.positions[key] == nil and q ~= nil and inst ~= nil and q.ask_paise and q.bid_paise then
            local ret = pr.features.ret_5m
            if ret ~= nil and ret >= p.min_ret then
                table.insert(picks, { key = key, score = ret, ask = q.ask_paise, bid = q.bid_paise, tick = inst.tick_paise })
            end
        end
    end

    table.sort(picks, function(a, b)
        if a.score ~= b.score then return a.score > b.score end
        return a.key < b.key
    end)

    local flat_ms = nivra.ist_cutoff_ms(at, math.floor(p.flat_minute / 60), p.flat_minute % 60)
    for i = 1, math.min(slots, #picks) do
        local pk = picks[i]
        local max_price = nivra.adjust_tick_paise(pk.ask, p.headroom_bps, pk.tick, "up")
        local target = nivra.adjust_tick_paise(pk.ask, p.target_bps, pk.tick, "down")
        local stop = nivra.adjust_tick_paise(pk.ask, -p.stop_bps, pk.tick, "down")
        if stop > 0 and stop < pk.bid and target > max_price then
            table.insert(actions, {
                instrument_key = pk.key,
                side = "buy",
                max_price_paise = max_price,
                rationale = "momentum_entry",
                exit_intent = {
                    target_paise = target,
                    stop_paise = stop,
                    time_ms = math.min(at + p.hold_ms, flat_ms),
                },
            })
        end
    end
    return actions
end
```

---

## 2. Bar Strategies (`archive_bars_luau_v1`)

Define `function on_bars(at_ms, split, bars, execution, params, state)`.

- `at_ms`: integer epoch ms of this bar timestamp.
- `split`: `"training"` or `"test"`.
- `bars`: strict read-only table:
  - `bars.len`: number of instruments in this batch
  - `bars.id`: 1-based array of positive ascending integer instrument IDs
  - `bars.close_paise`: 1-based array of integer close prices
  - `bars.open_paise`, `bars.high_paise`, `bars.low_paise`, `bars.volume`: 1-based arrays, or `false` in a projected batch
- `execution`: `false` or strict read-only table `{ reset (bool), cash_paise, held (map id -> units), entry_paise (map id -> paise) }`. Drop any simulated book state when `execution and execution.reset`.
- `params`: frozen strict params table.
- `state`: mutable Luau table persisting across all batches in the run.
- **Return**: 1-based gapless array of `{ id = <int>, units = <0..1000000> }` (at most one target per `bars.id`; `units = 0` exits; `{}` holds).

### Example (`archive_bars_luau_v1`)

```lua
function on_bars(at_ms, split, bars, execution, params, state)
    if state.rings == nil or (execution and execution.reset) then
        state.rings = {}
    end
    local out = {}
    local held = execution and execution.held or {}
    local cash = execution and execution.cash_paise or (params.capital_rupees * 100)
    local open_count = 0
    for _ in next, held do open_count += 1 end

    for i = 1, bars.len do
        local id = bars.id[i]
        local close = bars.close_paise[i]
        local ring = state.rings[id]
        if ring == nil then
            ring = nivra.ring(params.lookback)
            state.rings[id] = ring
        end
        ring:push(close)
        if ring:is_full() then
            local mean = ring:mean()
            local is_held = held[id] ~= nil and held[id] > 0
            if is_held and close >= mean then
                table.insert(out, { id = id, units = 0 })
            elseif not is_held and open_count < params.max_positions and close < mean * (1 - params.dip_bps / 10000) then
                local units = math.floor(math.min(params.per_name_rupees * 100, cash) / close)
                if units >= 1 then
                    table.insert(out, { id = id, units = units })
                    cash -= units * close
                    open_count += 1
                end
            end
        end
    end
    return out
end
```

---

## 3. Rankers (`ranker_luau_v1`)

Define `function score(snapshot)`.

- `snapshot`: strict read-only table `{ at_ms, rows }` where `snapshot.rows` maps instrument keys (e.g., `"NSE_EQ|..."`) to feature tables (`snake_case` finite numbers).
- **Return**: a non-empty table mapping instrument keys from `snapshot.rows` to finite numeric scores.

---

## Fast Verification (`nivra strategy-check`)

Before spending a backtest trial, verify syntax, sandbox rules, types, and contract compliance locally with `bash`:

```sh
nivra strategy-check --source strategies/<name>/draft.luau --params strategies/<name>/draft.json --kind action
```

- `--kind`: `action`, `bar`, or `ranker` (inferred from entrypoint if omitted).
- `--params`: optional; defaults to `<source>.params.json` beside the source if present, else `{}`.
- Runs the script in the exact embedded Luau sandbox on a synthetic market/fixture and reports contract errors (`syntax_error`, `entrypoint_missing`, `runtime_error`, `output_invalid`, `action_price_tick`, `action_stop_required`, `action_strategy_buy_units`) with line numbers in milliseconds. A pass verifies contract compliance, never profitability.

## Acceptance Thresholds (Quote-Tape Backtests)

Defaults (overridable by planner `strategy_acceptance`):
- `min_trades`: >= 10 closed trades (`too_few_trades`)
- `min_net_pnl`: > `"0"` net P&L after costs (`net_pnl_too_low`)
- `max_drawdown_bps`: <= 300 bps of replay capital (`drawdown_too_deep`)
- `min_tape_dates`: >= 3 distinct session dates with strategy calls (`too_few_tape_dates`)
- `max_failure_bps`: <= 100 bps of calls (`too_many_strategy_failures`)
- `open_positions`: 0 at end of tape (`open_positions_at_end`) — set `exit_intent.time_ms` or sell before session close so replays end flat.
