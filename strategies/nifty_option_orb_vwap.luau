--[[ Nifty option opening range breakout with a session-average filter
(Crabel, "Day Trading with Short Term Price Patterns and Opening Range
Breakout", 1990; Zarattini and Aziz, "Volume Weighted Average Price (VWAP):
The Holy Grail for Day Trading Systems", SSRN 4631351, 2023).

Rule: the first `range_minutes` one-minute spot bars set the range. After it,
when the last completed bar closes `breakout_bps` beyond the range and spot
still holds there, buy a call above the high or a put below the low. Spot must
be on the same side of the session average, have moved `min_momentum_bps` the
same way over `momentum_minutes`, and be no more than `max_chase_bps` past the
level. The contract is at the money, or one strike in the money, with a tight
spread and enough displayed depth.

Exits are fixed at entry: a premium stop, a premium target, and a time exit
after `hold_ms` (time decay) or at `flat_minute` IST, whichever comes first.

The index trades no volume, so the session average is the mean typical price
of the spot bars, not a true VWAP. Bars are sampled from the ticks the host
received. If any bar of the opening range is missing, as after a mid-session
restart, the strategy does not guess the range and stays out. Long premium only.
ABI strategy_actions_luau_v1.
]]

local RATIONALE = "nifty opening range breakout"

local PARAM_KEYS = {
    "breakout_bps",
    "cooldown_ms",
    "edge_margin",
    "first_entry_minute",
    "flat_minute",
    "headroom_bps",
    "hold_ms",
    "last_entry_minute",
    "max_chase_bps",
    "max_entries_per_day",
    "max_itm_strikes",
    "max_otm_strikes",
    "max_premium",
    "max_range_bps",
    "max_spread_bps",
    "min_days_to_expiry",
    "min_depth_lots",
    "min_momentum_bps",
    "min_premium",
    "min_range_bps",
    "momentum_minutes",
    "range_minutes",
    "stop_bps",
    "target_bps",
}

local DIRECTIONS = {
    { option = "CE", label = "call", sign = 1 },
    { option = "PE", label = "put", sign = -1 },
}

local function is_finite(x)
    return type(x) == "number" and x == x and x ~= math.huge and x ~= -math.huge
end

local function parse_params(raw)
    if type(raw) ~= "table" then
        return nil
    end
    local p = {}
    for i = 1, #PARAM_KEYS do
        local key = PARAM_KEYS[i]
        local val = tonumber(rawget(raw, key))
        if not is_finite(val) then
            return nil
        end
        p[key] = val
    end
    return p
end

-- Bars as { minute, open, high, low, close } in paise, mirrored for a down
-- move so one long rule reads both directions.
local function oriented(bars, sign)
    if type(bars) ~= "table" then
        return nil
    end
    local out = {}
    for i = 1, #bars do
        local bar = bars[i]
        if type(bar) ~= "table" then
            return nil
        end
        local m = rawget(bar, "minute")
        local o = rawget(bar, "open_paise")
        local h = rawget(bar, "high_paise")
        local l = rawget(bar, "low_paise")
        local c = rawget(bar, "close_paise")
        if not (is_finite(m) and is_finite(o) and is_finite(h) and is_finite(l) and is_finite(c)) then
            return nil
        end
        if o <= 0 or h <= 0 or l <= 0 or c <= 0 then
            return nil
        end
        local so, sh, sl, sc = sign * o, sign * h, sign * l, sign * c
        out[i] = {
            minute = m,
            open = so,
            high = math.max(sh, sl),
            low = math.min(sh, sl),
            close = sc,
        }
    end
    return out
end

-- A buy of one contract with its premium stop, target and time exit, or nil
-- when a guard refuses it. The runtime sizes it in whole lots.
local function buy(obs, p, row, rationale)
    local key = row.instrument_key
    local quote = obs.quotes[key]
    local inst = obs.instruments[key]
    if quote == nil or inst == nil then
        return nil
    end
    local bid = quote.bid_paise
    local ask = quote.ask_paise
    local tick = inst.tick_paise
    if not (is_finite(bid) and is_finite(ask) and is_finite(tick)) then
        return nil
    end
    if bid <= 0 or ask < bid or tick <= 0 then
        return nil
    end
    local lot = row.lot_size
    if not is_finite(lot) or lot <= 0 then
        return nil
    end
    if (ask - bid) * 20000 > p.max_spread_bps * (ask + bid) then
        return nil
    end
    if math.min(quote.bid_units, quote.ask_units) < p.min_depth_lots * lot then
        return nil
    end
    local min_premium_paise = p.min_premium * 100
    local max_premium_paise = p.max_premium * 100
    if ask < min_premium_paise or ask > max_premium_paise or row.affordable_lots < 1 then
        return nil
    end
    local cost_bps = row.round_trip_cost_bps
    if not is_finite(cost_bps) or p.target_bps < p.edge_margin * cost_bps then
        return nil
    end
    local ok_max, max_price_paise = pcall(nivra.adjust_tick_paise, ask, p.headroom_bps, tick, "up")
    local ok_tgt, target_paise = pcall(nivra.adjust_tick_paise, ask, p.target_bps, tick, "down")
    local ok_stp, stop_paise = pcall(nivra.adjust_tick_paise, ask, -p.stop_bps, tick, "down")
    if not (ok_max and ok_tgt and ok_stp) then
        return nil
    end
    if stop_paise <= 0 or stop_paise >= bid or target_paise <= max_price_paise then
        return nil
    end
    -- One lot must fit the sleeve's policy, or the gate would refuse every call.
    local sizing = obs.sizing
    local equity = obs.book.equity_paise
    local risk_paise = lot * (max_price_paise - stop_paise) + lot * ask * cost_bps / 10000
    if risk_paise > equity * sizing.risk_per_trade_bps / 10000 then
        return nil
    end
    if lot * max_price_paise > equity * sizing.max_position_bps / 10000 then
        return nil
    end
    local at = obs.at_ms
    local flat_hour = math.floor(p.flat_minute / 60)
    local flat_min = p.flat_minute % 60
    local flat_ms = nivra.ist_cutoff_ms(at, flat_hour, flat_min)
    if flat_ms == nil then
        return nil
    end
    local exit_ms = math.min(at + p.hold_ms, flat_ms)
    return {
        instrument_key = key,
        side = "buy",
        max_price_paise = max_price_paise,
        rationale = rationale,
        exit_intent = {
            target_paise = target_paise,
            stop_paise = stop_paise,
            time_ms = exit_ms,
        },
    }
end

-- The first contract, nearest the money first, that passes every guard.
-- Moneyness is in strikes: 0 at the money, negative in it, positive out.
local function pick(obs, p, option_code, sign, rationale)
    local rows = obs.options.rows
    if type(rows) ~= "table" then
        return nil
    end
    local candidates = {}
    for i = 1, #rows do
        local row = rows[i]
        local money = sign * row.offset
        if row.option == option_code and money >= -p.max_itm_strikes and money <= p.max_otm_strikes then
            table.insert(candidates, {
                abs_money = math.abs(money),
                money = money,
                key = row.instrument_key,
                row = row,
            })
        end
    end
    table.sort(candidates, function(a, b)
        if a.abs_money ~= b.abs_money then
            return a.abs_money < b.abs_money
        end
        if a.money ~= b.money then
            return a.money < b.money
        end
        return a.key < b.key
    end)
    for i = 1, #candidates do
        local action = buy(obs, p, candidates[i].row, rationale)
        if action ~= nil then
            return action
        end
    end
    return nil
end

local function signal(view, p, bars, spot, now_minute)
    local start = view.open_minute
    local range_minutes = math.floor(p.range_minutes)
    local range_end = start + range_minutes
    local opening = {}
    local done = {}
    for i = 1, #bars do
        local b = bars[i]
        if b.minute >= start and b.minute < range_end then
            table.insert(opening, b)
        end
        if b.minute >= start and b.minute < now_minute then
            table.insert(done, b)
        end
    end
    if #opening ~= range_minutes or now_minute <= range_end or #done == 0 then
        return false
    end
    local last_done = done[#done]
    if last_done.minute < now_minute - 1 then
        return false
    end
    local high = opening[1].high
    local low = opening[1].low
    for i = 2, #opening do
        if opening[i].high > high then
            high = opening[i].high
        end
        if opening[i].low < low then
            low = opening[i].low
        end
    end
    local scale = math.abs(spot) / 10000
    if scale <= 0 then
        return false
    end
    local range_bps = (high - low) / scale
    if range_bps < p.min_range_bps or range_bps > p.max_range_bps then
        return false
    end
    local level = high + p.breakout_bps * scale
    if last_done.minute < range_end or last_done.close < level or spot < level then
        return false
    end
    if spot > high + p.max_chase_bps * scale then
        return false
    end
    local typ_sum = 0
    for i = 1, #done do
        local b = done[i]
        typ_sum += (b.high + b.low + b.close) / 3
    end
    local average = typ_sum / #done
    local cutoff = now_minute - 1 - p.momentum_minutes
    local past_last = nil
    for i = 1, #done do
        if done[i].minute <= cutoff then
            past_last = done[i]
        end
    end
    return spot > average
        and past_last ~= nil
        and (spot - past_last.close) / scale >= p.min_momentum_bps
end

-- Time, slot and re-entry limits, checked before any signal.
local function may_enter(obs, p, now_minute)
    local view = obs.options
    if type(view) ~= "table" then
        return false
    end
    if now_minute < p.first_entry_minute or now_minute >= p.last_entry_minute then
        return false
    end
    if view.days_to_expiry < p.min_days_to_expiry then
        return false
    end
    local book = obs.book
    if next(obs.positions) ~= nil or book.open_positions >= book.max_positions then
        return false
    end
    if view.entries_today >= p.max_entries_per_day then
        return false
    end
    local last = view.last_exit_at_ms
    return type(last) ~= "number" or (obs.at_ms - last) >= p.cooldown_ms
end

function on_observation(obs)
    if type(obs) ~= "table" then
        return {}
    end
    local p = parse_params(rawget(obs, "params"))
    if p == nil then
        return {}
    end
    local at = rawget(obs, "at_ms")
    if not is_finite(at) then
        return {}
    end
    local now_minute = nivra.ist_minute(at)
    if not may_enter(obs, p, now_minute) then
        return {}
    end
    local view = obs.options
    local spot = view.spot_paise
    if not is_finite(spot) or spot <= 0 then
        return {}
    end
    for i = 1, #DIRECTIONS do
        local dir = DIRECTIONS[i]
        local bars = oriented(view.spot_bars, dir.sign)
        if bars == nil then
            return {}
        end
        if signal(view, p, bars, dir.sign * spot, now_minute) then
            local action = pick(obs, p, dir.option, dir.sign, RATIONALE .. " " .. dir.label)
            if action == nil then
                return {}
            end
            return { action }
        end
    end
    return {}
end
