---
name: strategy-abi
description: Practical Luau strategy guide for Nivra's five research arenas, with observation and return contracts, per-arena fields, params, timing, costs, resets, worked examples and zero-trade diagnosis.
---

# Nivra Luau Strategy ABIs

Submitted strategies run in an embedded deterministic Luau VM (no files, network, clock, randomness, subprocesses or shell libraries). Explore data/packages in `bash`; pass only causal logic and calibrated constants via params. Rust owns validation, cash, fees, fills, sizing and protection.

## Research Arenas and `evaluate`

| Arena | ABI / entrypoint | Explore (`evaluate`) | Validate (`request_validation`) |
| --- | --- | --- | --- |
| `cash_swing` | `archive_bars_luau_v1`, `on_bars(at_ms, split, bars, execution, params, state)` | `archive_bars` daily bars, 70% instrument split, 12-month warm-up, three folds, normal costs + +10 bps adverse slippage. | Held-out 30% instruments + validate block, independent book, same stress. |
| `cash_intraday` | `strategy_actions_luau_v1`, `on_observation(obs)` | `minute_replay` proxy: prior-session top-N liquid NSE cash, synthetic spread (`spread_bps`/side normal + doubled), MIS costs both legs, 15:15 IST square-off, frozen latency. | Recorded `quote_replay` at 50 ms default latency + stress (double latency/slippage); falls back to held-out 30% `minute_replay` if quote coverage lacks a session or 8 ISO weeks. |
| `options:open`, `options:midday`, `options:afternoon` | `strategy_actions_luau_v1`, `on_observation(obs)` | `option_backtest`: Nifty weekly option minute releases, nearest usable expiry per session, normal + doubled spread, slot rules. | Recent validate block + pinned `nifty_options_minute_2017` challenge; each block fresh book, both spreads. |

`evaluate` takes exactly:

```json
{"arena":"cash_intraday","source_path":"strategies/<name>/draft.luau",
 "params":{"lookback":20},"parent_candidate":null}
```

- `arena`: one of the five names; `source_path`: workspace `.luau` path (`strategies/<name>/draft.luau`, `scratch/<name>.luau`, reference path).
- `params`: parameter **object** (not JSON string/array/null/path) becoming frozen `params`; reference `.params.json` wraps it under `"params"` — pass inner object. Invalid shape -> `research_params_invalid`.
- `parent_candidate`: null for a baseline or a scored parent on this arena, partition and evaluator. Keep the original parent on repeats.

Run `nivra strategy-check` before `evaluate`. An exact repeat reuses its score. Compare the child's results with `parent_comparison`.

## Sandbox and Luau Pitfalls

Available: `table`, `string`, `math`, `utf8`, `bit32`, `buffer`, `vector`, frozen `nivra`. Unavailable: `os`, `io`, `package`, `require`, `load`, `dofile`, `loadfile`, `print`, `debug`, `coroutine`, `collectgarbage`, `gcinfo`, `getfenv`, `setfenv`, `newproxy`, `math.random`, `math.randomseed`. Host/stdlib tables are read-only; script globals are allowed.

Per call: source <=256 KiB; heap 16/128 MiB (action/bar); instruction ticks + wall deadline bounded (action call 250 ms); <=32 actions; bar target units 0..1,000,000; ring cap 1..2048, max 4096/32,768 rings; stats arrays <=65,536. Money/time whole <=2^53; reject NaN/Inf.

- **1-based arrays**: gapless `1..n`; `ring:get(1)` oldest.
- **`0`/`""` truthy**: only `false`/`nil` falsy; test `x > 0`, `#s > 0`, and `v == v and v ~= math.huge and v ~= -math.huge` for finite.
- **Strict read-only records**: host records (`obs`, `book`, `sizing`, `costs`, `options`, positions/quotes/instruments values, `bars`, `execution`, `params`) throw `unknown field: <name>` on absent reads and refuse writes. Use `rawget(params, "key")` for optional params. Map containers (`quotes`, `positions`, `instruments`, `features`) return nil for absent keys; absent optional record fields are `false`.
- **Order**: `pairs()`/`next` unspecified; use `nivra.sorted_keys(t)`. `table.sort` unstable: deterministic tie-break (`score`, then key/id).
- **Rings/state**: allocate rings once in globals/`state`; valid finite values only; `push_bar(high,low,close)` needs valid range/close. Globals persist across successful calls; after runtime/output error the VM is discarded and reloaded next call. Optional `on_start(params)` runs once after load.

### `nivra.*` Helpers

- Prices: `nivra.adjust_tick_paise(price_paise, bps, tick_paise, mode)` / `nivra.round_tick_paise(price_paise, tick_paise, mode)` (`mode` `"down"|"up"|"nearest"`); `nivra.bps_diff(a,b)` (nil if undefined). Whole numbers where required.
- Time: `nivra.ist_minute(at_ms)` (`555` 09:15, `915` 15:15), `nivra.ist_day(at_ms)`, `nivra.ist_cutoff_ms(at_ms,hour,minute)` (same IST date epoch ms or nil). Derive all timing from `at_ms`/`obs.at_ms`.
- Determinism: `nivra.sorted_keys(t)` -> 1-based array (numbers ascending, strings bytewise; other key types error).
- `nivra.math`: `log1p`, `expm1`, `erf`, `norm_cdf`, `hypot`, `norm_inv(p)` (nil outside (0,1)).
- `nivra.options`: `bs_price(kind,spot,strike,t,rate,vol)`, `bs_iv(kind,price,spot,strike,t,rate)`, `bs_greeks(...)` -> `{delta,gamma,theta,vega}|nil`; `kind` `"call"|"CE"|"put"|"PE"`.
- `nivra.stats`: `mean`, `median`, `mad`, `var(xs,ddof?)`, `std(xs,ddof?)`, `quantile(xs,q)`, `zscore(x,xs)`, `corr(xs,ys)`, `ols(xs,ys)` -> `{slope,intercept,r2}`; 1-based arrays <=65,536, undefined nil.
- Rings: `nivra.ring(cap)`; `:push(v)`, `:push_bar(high,low,close)`, `:len()`/`#r`, `:cap()`, `:is_full()`, `:get(pos)` (1 oldest), `:last()`, `:sum()`, `:mean()`, `:std()`, `:min()`, `:max()`, `:ema(period)`, `:wilder_rsi(period)`, `:atr(period)`; period methods nil until enough history.
- Builders: `nivra.buy(spec)`/`nivra.sell(spec)` copy `spec`, set side, convert `{reference_paise,bps,tick_paise,rounding?}` to `limit_price_paise` (up buy/down sell), remove pricing inputs; set all three together or none, never with `limit_price_paise`.

## Action ABI (`strategy_actions_luau_v1`)

Required `function on_observation(obs)`; optional `function on_start(params)`.

### `obs` Fields

- `obs.abi` = `"strategy_actions_luau_v1"`; `obs.at_ms` = epoch ms (minute end `minute_replay`; `minute_start+59,999` `option_backtest`; call time live/quote replay); `obs.params` frozen strict params.
- `obs.prospects`: 1-based `{key, rank, score, features}`; `features` map `snake_case -> finite number`, missing nil. **Not normally sorted**: `minute_replay` is prior-day liquidity order with `score=abs_move`; live/quote can include residents/ranked names. Filter/sort yourself. Options have empty prospects; cash has no options rows.
- `obs.quotes`: map key -> strict `{bid_paise, ask_paise, last_paise, bid_units, ask_units, at_ms}`; prices int or `false`; `last_paise` always `false` in all current arenas. Executable only with both prices >0 and units >0; stale/one-sided are not. `at_ms` is quote clock (minute replay minute-end; option backtest observation time; live/recorded original receipt within 2 s age).
- `obs.positions`: map held key -> strict `{units, entry_paise, mark_paise, marked_at_ms, exit_intent}`; `exit_intent` = `{target_paise, stop_paise, time_ms}`, absent fields `false`. Rust enforces stored exits; `revise_exit` only for a real rule.
- `obs.instruments`: map allowed action keys -> strict `{key, tick_paise, lot_size}`; actions only on keys here (off-tick -> `action_price_tick`); option lot_size = contract lot.
- `obs.book`: `{sleeve, equity_paise, cash_paise, open_positions, max_positions, realised_today_paise, drawdown_bps}` (`sleeve` `"cash_intraday"|"options"`; spendable cash, marked equity, drawdown from allocated capital). Check `slots = max_positions - open_positions`.
- `obs.sizing`: `{risk_per_trade_bps, max_position_bps, max_positions}`; Rust sizes buys from policy/stop/cash; never set buy `units`.
- `obs.costs`: `{slippage_bps, brokerage_bps, exchange_bps, sebi_bps, stamp_duty_buy_bps, gst_bps, buy_bps, sell_bps}` (bps); current arenas set `buy_bps`/`sell_bps`=0; use named components + quote spread for target margin.
- `obs.options`: `false` for cash; options strict table with `underlying_key`, `spot_paise`, `spot_age_ms`, `expiry` (date string), `days_to_expiry`, `expiry_day` bool, `atm_strike_paise`, `open_minute` (IST minute e.g. 555), `entries_today`, `last_exit_at_ms` (int/false), causal regime fields (`atm_iv`, `iv_skew`, `rv_20d`, `iv_rv_ratio`, `pcr_oi`, `pcr_depth`, `prior_close_paise`, `prior_high_paise`, `prior_low_paise`, `overnight_gap_bps` — each finite number or `false` when unavailable), `spot_bars`, `rows`:
  - `spot_bars`: 1-based oldest-first `{minute, open_paise, high_paise, low_paise, close_paise}` through current minute; last bar current (forming live); missing minutes may be absent; no future bars.
  - `rows`: 1-based `{instrument_key, option ("CE"|"PE"), strike_paise, offset, lot_size, bid_paise, ask_paise, spread_ticks, depth_lots, quote_age_ms, open_interest, lot_cash_paise, affordable_lots, round_trip_cost_bps}`. `offset` = strikes from ATM (negative below); `spread_ticks=(ask-bid)/5`; `depth_lots=bar volume/lot_size`; `quote_age_ms` 0 backtest/variable live; `open_interest` count/`false`; `lot_cash_paise` = one lot at ask + buy fee; `affordable_lots` = whole lots from book cash; `round_trip_cost_bps` includes fees + spread. Rows include `abs(offset)<=3` plus held contracts outside band; empty chain is not a signal. Never buy on expiry day (`expiry_day` or `days_to_expiry<=0`): refused `action_option_expiry` as strategy failure. Check `affordable_lots>=1`, `depth_lots>=1`, `lot_size>0`, two-sided positive quotes, slot/entry cutoff, `entries_today`, `last_exit_at_ms`.

#### Feature Availability

Only these feature names exist (`nil` when unavailable):

| Feature | Live / quote replay | `minute_replay` |
| --- | --- | --- |
| `price` | current price rupees | spread-adjusted bid proxy rupees |
| `move_bps`, `absolute_move_bps` | retained-window move | <=20 one-minute sample move |
| `market_relative_bps`, `absolute_market_relative_bps` | move minus median | move minus scanned median |
| `minutes_since_open` | from open | from 09:15 |
| `range_position`, `volatility_bps` | retained samples 0..1 / return std | same one-minute samples |
| `traded_value` | price * session volume | cumulative close * volume proxy |
| `circuit_distance_bps` | real circuit distance | synthetic +/-10% band around prior close/first open |
| `session_vwap` | live VWAP when present | cumulative typical-price volume |
| `rel_volume_tod` | volume / time-of-day average | volume / prior-session baseline; absent first session and before 5 minutes |
| `book_imbalance` | live buy-quantity share 0..1 | `(close-low)/(high-low)` clamped 0..1 |
| `market_move_bps` | median retained-window move across universe | median 1-minute sample move across selected universe |
| `prev_close`, `prev_high`, `prev_low`, `overnight_gap_bps`, `atr_20d_bps`, `ret_5d_bps`, `dist_high_20d_bps` | optional causal daily context when present | causal prior-session OHLC, gap, 20d ATR, 5d return, distance to 20d high (absent first session) |
| `best_bid`, `best_ask`, `best_bid_qty`, `best_ask_qty`, `spread_fraction` | only when live metadata exists | **always nil** |

In `minute_replay`, prospects exclude held keys; quotes cover selected keys with a current bar; bid/ask are bar close moved apart by `spread_bps` (normal/doubled, tick-rounded); display units are bar volume split by close position; `last_paise` is false. Compute spread from quotes. Never depend on live-only features in `minute_replay`.

### Action Return Contract

Return a 1-based gapless array of <=32 action tables or `{actions = (...)}` with no other keys; `{}` holds. Allowed action fields only:

- `instrument_key` (in `obs.instruments`), `side` = `"buy"|"sell"|"revise_exit"`; `rationale` string <=2048 bytes; optional `conviction` finite `(0,1]` buy only.
- Buy: `max_price_paise` or `limit_price_paise` (not both/not min), positive whole tick multiple; **no `units`** (else `action_strategy_buy_units`). Every order is IOC against the current executable quote after `obs.costs.slippage_bps` (rounded up to tick): `max_price_paise` **must strictly clear** `ask_paise * (1 + slippage_bps / 10000)` rounded up to `tick_paise` (zero headroom / `max_price_paise == ask_paise` is 100% unfillable and rejected with `price_above_max` in live paper and backtests; use `>= 10 bps` headroom for cash intraday, `25 bps` recommended, and `>= 30 bps` for options). Required `exit_intent`: `{target_paise, stop_paise, time_ms}` with `stop_paise>0`, `stop_paise<bid_paise`, `target_paise>max_price_paise`, `target_paise>stop_paise`, future `time_ms>obs.at_ms` (set a time for flat-at-end).
- Sell: `min_price_paise` or `limit_price_paise` (not both), tick multiple, `units` positive <= held units; `exit_intent` optional/false. `revise_exit`: held key only, no price/units, non-empty `exit_intent`.

Off-tick, missing stop, expired time, unheld sell/revise, empty revise or stop-not-below-price are contract failures; `sleeve_cash_insufficient`, `sleeve_positions_full`, `size_below_lot`, `sizing_policy_exceeded`, `price_above_limit`, `quote_unavailable` are book rejections. Avoid duplicate actions per key; sort deterministically.

## Bar ABI (`archive_bars_luau_v1`)

`function on_bars(at_ms, split, bars, execution, params, state)`.

- `at_ms`: integer epoch ms. `split`: `"training"|"test"`.
- `bars` strict read-only: `len`, `id` (ascending positive integer ids), `close_paise` (1-based ints), `open_paise`, `high_paise`, `low_paise`, `volume`, and `market` (`false` in projected translation probes; otherwise strict table `{equal_weight_ret_bps, market_vol_20d_bps, breadth_above_20ma_bps, breadth_above_50ma_bps, advancers, decliners, total}` computed causally over the active split only). In a projected translation probe open/high/low/volume/market are `false` (only close/id numbers): guard `bars.high_paise ~= false` and `bars.market ~= false` before access; real backtests supply all columns. Ids are archive instrument ids, not symbols.
- `execution`: `false` or strict `{reset (bool), cash_paise, held (map id->units), entry_paise (map id->paise)}`; `held[id]` nil when flat. It reflects earlier fills only; current targets fill next observed batch open in the same split, never this batch's close.
- `params`: frozen strict params. `state`: mutable table persisting whole run across batches/folds/splits.
- Return 1-based gapless array of `{id, units}` (whole id from `bars.id`, units 0..1,000,000; `units = 0` exits all, positive opens/targets long; max one target per id; omit id to hold). `{}` holds. Bar strategies are long-only; duplicate/invalid ids, gaps, non-integers or out-of-range units refuse `output_invalid`.

### Reset, Fills, Folds

- `execution.reset` is true at first training batch and first test-split batch (fresh book); test folds share one continuing book, no fold reset. Drop simulated book/order/cash/cooldown state at reset but **never clear rings/indicators**: test starts flat with warm history; clearing rings forces re-warm-up and often zero test trades. Prefer `execution.held`, `execution.cash_paise`, `execution.entry_paise` as truth.
- Explore scores after 12-month warm-up in three test folds; Validate is one held-out 30% block. Pending sells fill before buys next open; CNC same-session credit defaults 80% (rest settles later); fills pay delivery costs + >=1 paise adverse rounding; final pending discarded; open terminal marked at close (`cash_swing` allows; intraday/options require flat). Stress adds 10 bps slippage on test book; cash swing uses `unit: day`.

## Worked Examples

These `luau` blocks are regression-tested in the VM: documented fields, safe defaults, deterministic sort, exits/stops/targets/reset.

### Cash Intraday Action

Uses only `price`, `move_bps`, `session_vwap` (present in live, quote replay and `minute_replay`); never `last_paise` or live-only depth. No `units` on buy; defaults stop entries 14:20 IST and flat 15:05 IST.

```luau
--!nonstrict
local function num(v)
    if type(v) == "number" and v == v and v ~= math.huge and v ~= -math.huge then return v end
end
local function pnum(p, key, default) return num(rawget(p, key)) or default end
local function fnum(f, key) return num(f[key]) end
function on_observation(obs)
    local p, at, actions = obs.params, obs.at_ms, {}
    if obs.options ~= false then return actions end
    if nivra.ist_minute(at) >= pnum(p, "last_entry_minute", 860) then return actions end
    local slots = obs.book.max_positions - obs.book.open_positions
    if slots <= 0 then return actions end
    local flat_minute = pnum(p, "flat_minute", 905)
    local flat_ms = nivra.ist_cutoff_ms(at, math.floor(flat_minute / 60), flat_minute % 60)
    if flat_ms == nil then return actions end
    local hold_ms = pnum(p, "hold_ms", 900000)
    local min_runway = pnum(p, "min_runway_ms", 300000)
    local picks = {}
    for i = 1, #obs.prospects do
        local row = obs.prospects[i]
        local key = row.key
        local q, inst = obs.quotes[key], obs.instruments[key]
        if obs.positions[key] == nil and q ~= nil and inst ~= nil
            and q.bid_paise and q.ask_paise and q.bid_paise > 0 and q.ask_paise > 0
            and inst.tick_paise > 0 then
            local price, move, vwap = fnum(row.features, "price"),
                fnum(row.features, "move_bps"), fnum(row.features, "session_vwap")
            if price ~= nil and move ~= nil and vwap ~= nil and vwap > 0 then
                local above = (price / vwap - 1) * 10000
                if above >= pnum(p, "min_above_vwap_bps", 15)
                    and move >= pnum(p, "min_move_bps", 60) then
                    table.insert(picks, { key = key, score = move, ask = q.ask_paise,
                        bid = q.bid_paise, tick = inst.tick_paise })
                end
            end
        end
    end
    table.sort(picks, function(a, b)
        if a.score ~= b.score then return a.score > b.score end
        return a.key < b.key
    end)
    local headroom = pnum(p, "headroom_bps", 25)
    local target_bps = pnum(p, "target_bps", 250)
    local stop_bps = pnum(p, "stop_bps", 100)
    for i = 1, math.min(slots, #picks) do
        local pk = picks[i]
        local max_price = nivra.adjust_tick_paise(pk.ask, headroom, pk.tick, "up")
        local target = nivra.adjust_tick_paise(pk.ask, target_bps, pk.tick, "down")
        local stop = nivra.adjust_tick_paise(pk.ask, -stop_bps, pk.tick, "down")
        local time_ms = math.min(at + hold_ms, flat_ms)
        if stop > 0 and stop < pk.bid and target > max_price
            and time_ms > at + min_runway then
            table.insert(actions, {
                instrument_key = pk.key, side = "buy",
                max_price_paise = max_price, rationale = "above_vwap_momentum",
                exit_intent = { target_paise = target, stop_paise = stop, time_ms = time_ms },
            })
        end
    end
    return actions
end
```

### Nifty Options Action

Uses `obs.options`/rows, refuses expiry day, empty chain, unaffordable/thin rows, checks `round_trip_cost_bps`, no buy `units`, and no cash-only features. Set `first_entry_minute`/`last_entry_minute`/`flat_minute` for the chosen slot.

```luau
--!nonstrict
local function num(v)
    if type(v) == "number" and v == v and v ~= math.huge and v ~= -math.huge then return v end
end
local function pnum(p, key, default) return num(rawget(p, key)) or default end
function on_observation(obs)
    local view, p = obs.options, obs.params
    if view == nil or view == false or obs.book.sleeve ~= "options" then return {} end
    if view.expiry_day or view.days_to_expiry < 1 then return {} end
    local now = nivra.ist_minute(obs.at_ms)
    local first, last = pnum(p, "first_entry_minute", 560), pnum(p, "last_entry_minute", 630)
    if now < first or now >= last then return {} end
    if next(obs.positions) ~= nil then return {} end
    if view.entries_today > 0 and pnum(p, "one_entry_per_day", 1) > 0 then return {} end
    local flat_minute = pnum(p, "flat_minute", 645)
    local flat_ms = nivra.ist_cutoff_ms(obs.at_ms, math.floor(flat_minute / 60), flat_minute % 60)
    if flat_ms == nil then return {} end
    local time_ms = math.min(obs.at_ms + pnum(p, "hold_ms", 1200000), flat_ms)
    if time_ms <= obs.at_ms then return {} end
    local bars = view.spot_bars
    local n = #bars
    if n < 4 then return {} end
    local last_bar, prev = bars[n], bars[n - 3]
    if last_bar == nil or prev == nil or last_bar.minute ~= now then return {} end
    local spot = view.spot_paise
    if type(spot) ~= "number" or spot <= 0 or prev.close_paise <= 0 then return {} end
    local impulse = (spot / prev.close_paise - 1) * 10000
    local min_impulse = pnum(p, "min_move_bps", 25)
    local want = if impulse >= min_impulse then "CE"
        elseif impulse <= -min_impulse then "PE" else nil
    if want == nil then return {} end
    local max_age = pnum(p, "max_quote_age_ms", 2000)
    local max_cost = pnum(p, "max_round_trip_bps", 120)
    local max_offset = pnum(p, "max_abs_offset", 1)
    local headroom = pnum(p, "headroom_bps", 40)
    local target_bps, stop_bps = pnum(p, "target_bps", 3500), pnum(p, "stop_bps", 1600)
    local cost_mult = pnum(p, "target_cost_multiple", 4)
    local best = nil
    for i = 1, #view.rows do
        local row = view.rows[i]
        if row.option == want and math.abs(row.offset) <= max_offset
            and row.affordable_lots >= 1 and row.depth_lots >= 1
            and row.lot_size > 0 and row.quote_age_ms <= max_age then
            local q, inst = obs.quotes[row.instrument_key], obs.instruments[row.instrument_key]
            if q ~= nil and inst ~= nil and q.bid_paise and q.ask_paise
                and q.bid_paise > 0 and q.ask_paise >= q.bid_paise and inst.tick_paise > 0 then
                local cost = row.round_trip_cost_bps
                if type(cost) == "number" and cost > 0 and cost <= max_cost then
                    local limit = nivra.adjust_tick_paise(q.ask_paise, headroom, inst.tick_paise, "up")
                    local target = nivra.adjust_tick_paise(q.ask_paise, target_bps, inst.tick_paise, "down")
                    local stop = nivra.adjust_tick_paise(q.ask_paise, -stop_bps, inst.tick_paise, "down")
                    local clears = (target - limit) * 10000 >= cost_mult * cost * q.ask_paise
                    if stop > 0 and stop < q.bid_paise and target > limit and clears then
                        if best == nil or limit < best.limit
                            or (limit == best.limit and row.instrument_key < best.key) then
                            best = { key = row.instrument_key, limit = limit,
                                target = target, stop = stop }
                        end
                    end
                end
            end
        end
    end
    if best == nil then return {} end
    return { {
        instrument_key = best.key, side = "buy", max_price_paise = best.limit,
        rationale = "spot_impulse",
        exit_intent = { target_paise = best.target, stop_paise = best.stop, time_ms = time_ms },
    } }
end
```

### Cash Swing Bar Strategy

Preserves rings across `execution.reset`, resets only simulated book state, uses `execution` truth, guards projected OHLCV=false, emits deterministic gapless bounded targets.

```luau
--!nonstrict
local function num(v)
    if type(v) == "number" and v == v and v ~= math.huge and v ~= -math.huge then return v end
end
local function pnum(p, key, default) return num(rawget(p, key)) or default end
function on_bars(at_ms, split, bars, execution, params, state)
    local out = {}
    if bars == nil or bars.len == nil or bars.len == 0 then return out end
    local p = params
    local lookback = math.max(3, math.floor(pnum(p, "lookback", 20)))
    local max_positions = math.max(1, math.floor(pnum(p, "max_positions", 5)))
    local max_gap = pnum(p, "max_gap_bps", 2500) / 10000
    local entry_bps, exit_bps = pnum(p, "entry_bps", 100) / 10000, pnum(p, "exit_bps", 200) / 10000
    local per_pos = pnum(p, "per_position_paise", 2000000)
    local has_book = execution ~= false and execution ~= nil
    local fresh_book = has_book and execution.reset
    if state.rings == nil then state.rings = {} end
    if state.prev_close == nil or fresh_book then state.prev_close = {} end
    local held = if has_book then execution.held else {}
    local cash = if has_book then execution.cash_paise else pnum(p, "capital_paise", 0)
    local open_count = 0
    for _, units in next, held do if units > 0 then open_count += 1 end end
    local has_ohlc = bars.open_paise ~= false and bars.high_paise ~= false
        and bars.low_paise ~= false and bars.volume ~= false
    for i = 1, bars.len do
        local id, close = bars.id[i], bars.close_paise[i]
        if type(id) == "number" and id > 0 and type(close) == "number" and close > 0 then
            local ring = state.rings[id]
            if ring == nil then ring = nivra.ring(lookback + 1); state.rings[id] = ring end
            local prev = state.prev_close[id]
            local open = if has_ohlc then bars.open_paise[i] else close
            if prev ~= nil and prev > 0 and open > 0
                and math.abs(open / prev - 1) > max_gap then
                ring = nivra.ring(lookback + 1); state.rings[id] = ring
            end
            if has_ohlc then ring:push_bar(bars.high_paise[i], bars.low_paise[i], close)
            else ring:push(close) end
            state.prev_close[id] = close
            local units = held[id]
            local is_held = units ~= nil and units > 0
            if is_held and ring:len() >= lookback then
                local ma = ring:mean()
                if ma ~= nil and close < ma * (1 - exit_bps) then
                    table.insert(out, { id = id, units = 0 })
                    open_count -= 1
                end
            elseif not is_held and open_count < max_positions
                and ring:len() >= lookback and ring:is_full() then
                local ma = ring:mean()
                if ma ~= nil and close > ma * (1 + entry_bps) then
                    local budget = math.min(per_pos, math.floor(cash / (max_positions - open_count)))
                    local target = math.floor(budget / close)
                    if target >= 1 then
                        local units_target = math.min(target, 1000000)
                        table.insert(out, { id = id, units = units_target })
                        open_count += 1
                        cash -= units_target * close * 1.01
                    end
                end
            end
        end
    end
    return out
end
```

## Check a draft with `nivra strategy-check`

```sh
nivra strategy-check --source strategies/<name>/draft.luau \
  --params strategies/<name>/draft.json --kind action
nivra strategy-check --source strategies/<name>/draft.luau \
  --params strategies/<name>/draft.json --kind bar
```

- `--kind` `action|bar` (inferred from entrypoint if omitted); `--params` defaults to `<source>.params.json`, so pass `draft.json` explicitly for `draft.luau`.
- File may wrap `{"version":1,"params":{...}}` (plus `"sleeve":"options"` for options) or be bare object; checker extracts inner params and uses the options chain/spot fixture only with top-level `"sleeve":"options"`. For `evaluate` pass only the inner object. Bar files: `{"abi":"archive_bars_luau_v1","unit":"day","params":{...}}`.
- Runs exact embedded sandbox on synthetic markets: cash action 12 names/times/held+flat/quiet scans; options synthetic Nifty chain/spot; bar synthetic 8-name daily/minute batches with split reset/holdings. Reports `status`, `code`, `message`, `line`, `location`, counters/refusals (`syntax_error`, `entrypoint_missing`, `runtime_error`, `output_invalid`, `action_price_tick`, `action_stop_required`, `action_strategy_buy_units`, `action_time_exit_expired`, `action_sell_unheld`, `action_revise_empty`, `action_option_expiry`, `instruction_limit_exceeded`, `wall_deadline_exceeded`, `memory_limit_exceeded`). A contract-clean no-op passes and yields zero trades.

## Timing, Costs, Leakage, Acceptance

- **No leakage**: use only current observation/batch; never future rows/later closes/highs/lows, hidden files, network, environment, clock or randomness; no host paths, secrets, tokens or account data in scripts/params. No `print`/`io`; do not encode data in errors/actions. Shell analysis is not evidence; only host `evaluate`/`request_validation` results are.
- **Cash action (`minute_replay`)**: completed minute seen at minute end; pending fill first bar open at/after latency (50 ms -> next minute open); held protection triggers intrabar (stop first). Last call before MIS square-off 15:15 IST; open positions at square-off fail replay: set `time_ms` and `flat_minute` (fallbacks 15:05) via `nivra.ist_cutoff_ms(at_ms,...)`. Validate quote replay uses recorded full quotes with original receipts (`<=2 s`, positive depth); selection refresh <=1 s/residency <=10 s; gate at `now+latency` on original quotes/depth (later receipt -> `quote_unavailable`); stress doubles latency/slippage.
- **Options**: decision at `minute_start+59,999` sees bars through that minute (last `spot_bars` current minute). Buy fills next open + spread (refused above max `price_above_limit` or slot closed `options_slot_closed`); sell next open − spread; time exit first open at/after `time_ms` − spread; stop/target trigger/gapped open, stop first (`ambiguous_bars`); forced slot/session flatten; no expiry-day buys; missing bar -> `quote_unavailable`. Check slots/`entries_today`/`last_exit_at_ms`/`flat_minute`.
- **Bar**: fills next observed open same split (no same-batch fill), sells before buys; CNC same-session credit default 80% (rest settles later); pending carries across folds, final pending discarded; open terminal marked at close (swing allowed; intraday/options flat). Use `execution` truth; at `execution.reset` reset only simulated book/orders, keep rings/indicators. `split` is metadata, never future peek.
- **Fees**: cash swing = equity/ETF CNC delivery stack + slippage (default 5 bps) + >=1 paise adverse rounding, stress +10 bps slippage; same-session credit 80%. Cash intraday Explore = MIS stack both legs + slippage + synthetic spread (`spread_bps`/side default 1, doubled stress 2); Validate = real spread + MIS stack, stress double latency/doubled slippage (`max(2*slippage_bps, spread_bps)`). Options = `paper_costs_by_segment.NSE_FO` stack; slippage_bps not applied to fills, spread is fill cost (10 bps/side default, doubled 20); `round_trip_cost_bps` includes fees+spread. Targets must clear costs/spread with margin; zero fee/spread invalid.
- **Explore/acceptance**: `evaluate` returns `verdict` (`pass`/`reject`), `reason`, `candidate_id`, `family`, curve/yearly/drawdown/scenarios, `can_request_validation`. Clean gate rejects strategy failures, forbidden open positions, low trades/active sessions, drawdown over ceiling, bad scenario evidence, parent/fold failure (`paired_folds_not_improved`), or DSR below `min_dsr`/unavailable when required. Single-fold needs positive delta or parent risk-adjusted improvement; 3-fold needs pooled net >0, wins > half folds, positive median delta. ~8 correlated variants can close a family (`family_closed_pbo`). Duplicate behavior returns repeat/duplicate at no quota. Defaults (planner may override): quote-replay library needs held-out round trips >=10, net >0, drawdown <=300 bps, >=3 tape dates, failures <=100 bps calls, flat at end; options diagnostics track per-block acceptance (>=200 usable sessions, >=20 trades, positive net, zero failures, drawdown <=3000 bps on both spreads) while returned evidence/scenario gates score. Cash swing allows terminal open (marked close); intraday/options require flat.
- **Validate**: call `request_validation({"candidate_id":...})` only after a robust Explore pass with `can_request_validation: true`; spends one scarce look, returns `{passed, reason}` (null while queued); options require pinned `nifty_options_minute_2017`. Never tune on Validate, infer its PnL or reuse a partition look.

## Common Zero-Trade / Failure Bugs

1. **Bad features**: `ret_5m`, `vwap`, `rsi`, `atr`, `last_paise`, `book_depth` don't exist; `best_bid`/`best_ask`/`spread_fraction` always nil in `minute_replay`; `session_vwap`/`rel_volume_tod` absent before warm-up. Guard each with nil/finite checks.
2. **Unsorted prospects**: sort picks deterministically; `minute_replay` order is liquidity, not score.
3. **Pitfalls**: `0`/`""` truthy; optional record fields `false`; typos throw; `NaN` is `type=="number"`; guard divisors.
4. **Buy contract**: buy `units` (`action_strategy_buy_units`), missing stop (`action_stop_required`), stop>=bid, target<=max, off-tick, expired `time_ms` (`action_time_exit_expired`), unknown key. Let Rust size; valid tick-rounded stop/target/time clearing costs.
5. **Time/slot/expiry**: late entries past `last_entry_minute`, outside options slot, no exit before flat minute, option expiry day (`action_option_expiry`), `obs.options` false. Respect `entries_today`, `flat_minute`.
6. **Warm-up/state**: clearing bar rings on `execution.reset` kills test trades; `rel_volume_tod` needs prior session; action globals persist across days — reset daily counters/cooldowns on `nivra.ist_day(obs.at_ms)` change; bar `state` persists across folds/splits.
7. **Book/sizing**: ignoring free slots, buying held key, selling unheld/over-held, options `affordable_lots==0`/`depth_lots==0`, cash `size_below_lot`/`sizing_policy_exceeded`. Check before emitting.
8. **Cost-blind targets**: target inside spread/fees or barely above max loses after costs; `obs.costs.buy_bps/sell_bps` are 0, not full stack; option target clears `round_trip_cost_bps` with margin. Judge normal and doubled spread, not one cosmetic variant.
