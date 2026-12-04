--[[ Opening range breakout (Crabel, "Day Trading with Short Term Price Patterns and Opening Range Breakout", 1990; Zarattini, Barbon and Aziz, 2023). After the first range_minutes of the session, buy a stock at the top of its lookback range (range_position >= min_range_position), up min_move_bps, above session VWAP, on relative volume >= min_rel_volume, with a spread <= max_spread_bps, for entry_window_minutes after the range closes. Target and stop are volatility multiples floored at min_target_bps / min_stop_bps; the target must clear edge_margin times the round-trip cost. Exit by hold_ms or flat_minute IST. Long only. ABI strategy_actions_luau_v1.
]]

-- ---- shared action helpers (identical in every cash action strategy) ----
-- Features are rupees; quotes, ticks and every price handed back are integer
-- paise. A pick names its target and stop either as bps from the ask
-- (target_bps, stop_bps) or as an absolute price in fractional paise
-- (target_paise, stop_paise); both land on the tick grid, rounded down.

local function finite(v)
    return type(v) == "number" and v == v and v ~= math.huge and v ~= -math.huge
end

-- The named features, or nil when any is missing or not finite.
local function feats(f, ...)
    local out = table.create(select("#", ...))
    for i, name in { ... } do
        local v = f[name]
        if not finite(v) then
            return nil
        end
        out[i] = v
    end
    return table.unpack(out)
end

local function param(p, name)
    local v = tonumber(p[name])
    assert(v ~= nil and finite(v), "bad_param_" .. name)
    return v
end

-- Fractional paise to whole paise, rounded down; the epsilon absorbs float
-- noise such as 123.45 * 100 = 12344.999999999998.
local function floor_paise(paise)
    return math.floor(paise + 1e-6)
end

local function spread_bps(obs, key)
    local q = obs.quotes[key]
    if q == nil then
        return nil, nil
    end
    local ask, bid = q.ask_paise, q.bid_paise
    if not ask or not bid or ask <= 0 or bid <= 0 or ask < bid then
        return nil, nil
    end
    return (ask - bid) / ((ask + bid) / 2) * 10000, ask
end

local function round_trip_bps(costs, spread)
    return costs.buy_bps + costs.sell_bps + 2 * costs.slippage_bps + spread
end

local function entry(obs, p, pick)
    local key, ask = pick.key, pick.ask
    local q, inst = obs.quotes[key], obs.instruments[key]
    if q == nil or inst == nil then
        return nil
    end
    local bid, tick = q.bid_paise, inst.tick_paise
    if not bid or tick <= 0 then
        return nil
    end
    local max_price = nivra.adjust_tick_paise(ask, param(p, "headroom_bps"), tick, "up")
    local target, stop
    if pick.target_paise ~= nil then
        target = nivra.round_tick_paise(floor_paise(pick.target_paise), tick, "down")
    else
        target = nivra.adjust_tick_paise(ask, pick.target_bps, tick, "down")
    end
    if pick.stop_paise ~= nil then
        stop = nivra.round_tick_paise(floor_paise(pick.stop_paise), tick, "down")
    else
        stop = nivra.adjust_tick_paise(ask, -pick.stop_bps, tick, "down")
    end
    if not (stop < bid and target > max_price and stop > 0) then
        return nil
    end
    local at = obs.at_ms
    local flat = param(p, "flat_minute")
    local exit_ms = math.min(
        at + param(p, "hold_ms"),
        nivra.ist_cutoff_ms(at, math.floor(flat / 60), flat % 60)
    )
    return {
        instrument_key = key,
        side = "buy",
        max_price_paise = max_price,
        rationale = pick.rationale,
        exit_intent = { target_paise = target, stop_paise = stop, time_ms = exit_ms },
    }
end

-- Orders picks by score, ties by key, in the direction the Python original used.
local function order(picks, descending)
    table.sort(picks, function(a, b)
        if a.score ~= b.score then
            if descending then
                return a.score > b.score
            end
            return a.score < b.score
        end
        if descending then
            return a.key > b.key
        end
        return a.key < b.key
    end)
end

-- Gates time and slots, then lets `select` propose entries.
local function run_select(obs, select_fn, descending)
    local p = obs.params
    local at = obs.at_ms
    local actions = {}
    local last = param(p, "last_entry_minute")
    if at >= nivra.ist_cutoff_ms(at, math.floor(last / 60), last % 60) then
        return actions
    end
    param(p, "headroom_bps")
    param(p, "hold_ms")
    param(p, "flat_minute")
    local book = obs.book
    local slots = book.max_positions - book.open_positions
    local picks = select_fn(obs, p)
    order(picks, descending)
    for _, pick in picks do
        if slots <= 0 or #actions >= 32 then
            break
        end
        if obs.positions[pick.key] ~= nil or obs.instruments[pick.key] == nil then
            continue
        end
        local ok, action = pcall(entry, obs, p, pick)
        if ok and action ~= nil then
            table.insert(actions, action)
            slots -= 1
        end
    end
    return actions
end
-- ---- end shared helpers ----

local function select_picks(obs, p)
    local start, window = param(p, "range_minutes"), param(p, "entry_window_minutes")
    local min_range, min_move, min_rvol = param(p, "min_range_position"), param(p, "min_move_bps"), param(p, "min_rel_volume")
    local max_spread, hold_samples, margin = param(p, "max_spread_bps"), param(p, "hold_samples"), param(p, "edge_margin")
    local tvm, svm = param(p, "target_vol_multiple"), param(p, "stop_vol_multiple")
    local min_target, min_stop = param(p, "min_target_bps"), param(p, "min_stop_bps")
    local costs = obs.costs
    local picks = {}
    for _, row in obs.prospects do
        local key = row.key
        local minutes, price, vwap, rng, move, rvol, vol = feats(row.features,
            "minutes_since_open", "price", "session_vwap", "range_position", "move_bps",
            "rel_volume_tod", "volatility_bps")
        if minutes == nil then
            continue
        end
        if minutes < start or minutes >= start + window then
            continue
        end
        if rng < min_range or move < min_move then
            continue
        end
        if price <= vwap or rvol < min_rvol then
            continue
        end
        local spread, ask = spread_bps(obs, key)
        if spread == nil or spread > max_spread then
            continue
        end
        local swing = vol * math.sqrt(hold_samples)
        local target_bps = math.max(swing * tvm, min_target)
        local stop_bps = math.max(swing * svm, min_stop)
        if target_bps < margin * round_trip_bps(costs, spread) then
            continue
        end
        table.insert(picks, {
            key = key, ask = ask, score = rvol * move, rationale = "opening range breakout",
            target_bps = target_bps, stop_bps = stop_bps,
        })
    end
    return picks
end

function on_observation(obs)
    return run_select(obs, select_picks, true)
end
