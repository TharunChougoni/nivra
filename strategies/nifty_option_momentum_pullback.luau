--[[ Nifty option momentum pullback continuation (Raschke and Connors, "Street
Smarts", 1995, the "Holy Grail" trend pullback; Gao, Han, Li and Zhou, "Market
Intraday Momentum", JFE 2018, for intraday trend persistence).

Rule: over the last `trend_minutes` completed one-minute spot bars, require a
directional impulse of at least `min_impulse_bps` and the fast average of the
closes on the trend side of the slow one. After the impulse peaks, wait for
spot to give back between `min_retrace` and `max_retrace` of it. When the last
completed bar closes in the trend direction and spot trades through its
extreme, buy a call in an up trend or a put in a down trend. The contract is
the nearest to the money, up to `max_otm_strikes` out of it, that has a tight
spread, enough displayed depth and one affordable lot.

Exits are fixed at entry: a premium stop, a premium target, and a time exit
after `hold_ms` (time decay) or at `flat_minute` IST, whichever comes first.

Bars are sampled from the index ticks the host received. A gap in the window
keeps the strategy out until the window is whole again. Long premium only.
ABI strategy_actions_luau_v1.
]]

local RATIONALE = "nifty momentum pullback"

local PARAM_KEYS = {
    "cooldown_ms",
    "edge_margin",
    "fast_span",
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
    "max_retrace",
    "max_spread_bps",
    "min_days_to_expiry",
    "min_depth_lots",
    "min_impulse_bps",
    "min_premium",
    "min_pullback_minutes",
    "min_retrace",
    "slow_span",
    "stop_bps",
    "target_bps",
    "trend_minutes",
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

-- The spot bars of the last `trend_minutes` minutes before `now_minute`, in
-- bar order, or nil when any bar of the session is malformed. Every bar is
-- checked, but only the window is kept: this runs every minute.
local function window(view, p, now_minute)
    local bars = view.spot_bars
    if type(bars) ~= "table" then
        return nil
    end
    local huge = math.huge
    local start_min = now_minute - math.floor(p.trend_minutes)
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
        if not (type(m) == "number" and m == m and m ~= huge and m ~= -huge) then
            return nil
        end
        -- Positive and finite; NaN fails every comparison.
        if not (type(o) == "number" and o > 0 and o < huge) then
            return nil
        end
        if not (type(h) == "number" and h > 0 and h < huge) then
            return nil
        end
        if not (type(l) == "number" and l > 0 and l < huge) then
            return nil
        end
        if not (type(c) == "number" and c > 0 and c < huge) then
            return nil
        end
        if m >= start_min and m < now_minute then
            table.insert(out, bar)
        end
    end
    return out
end

-- Bars as { minute, open, high, low, close } in paise, mirrored for a down
-- move so one long rule reads both directions.
local function oriented(bars, sign)
    local out = {}
    for i = 1, #bars do
        local bar = bars[i]
        local sh, sl = sign * rawget(bar, "high_paise"), sign * rawget(bar, "low_paise")
        out[i] = {
            minute = rawget(bar, "minute"),
            open = sign * rawget(bar, "open_paise"),
            high = math.max(sh, sl),
            low = math.min(sh, sl),
            close = sign * rawget(bar, "close_paise"),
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

local function ema(values, span)
    local out = values[1]
    local alpha = 2 / (span + 1)
    for i = 2, #values do
        out += (values[i] - out) * alpha
    end
    return out
end

-- `done` is the window of completed bars, mirrored for the direction.
local function signal(view, p, done, spot)
    local size = math.floor(p.trend_minutes)
    if size < 2 then
        return false
    end
    if #done ~= size or done[1].minute < view.open_minute then
        return false
    end
    local closes = {}
    for i = 1, size do
        closes[i] = done[i].close
    end
    if ema(closes, p.fast_span) <= ema(closes, p.slow_span) then
        return false
    end
    local peak = 1
    for i = 2, size do
        if done[i].high > done[peak].high then
            peak = i
        end
    end
    -- The pullback needs completed bars after the peak, and a base before it.
    local min_pullback = math.floor(p.min_pullback_minutes)
    if peak == 1 or (size - peak) < min_pullback or peak >= size then
        return false
    end
    local high = done[peak].high
    local base = done[1].low
    for i = 2, peak do
        if done[i].low < base then
            base = done[i].low
        end
    end
    local impulse = high - base
    local scale = math.abs(spot) / 10000
    if scale <= 0 or impulse <= 0 or impulse / scale < p.min_impulse_bps then
        return false
    end
    local post_low = done[peak + 1].low
    for i = peak + 2, size do
        if done[i].low < post_low then
            post_low = done[i].low
        end
    end
    local retrace = (high - post_low) / impulse
    if retrace < p.min_retrace or retrace > p.max_retrace then
        return false
    end
    local last = done[size]
    return last.close > last.open
        and spot > last.high
        and spot <= high + p.max_chase_bps * scale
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
    local recent = window(view, p, now_minute)
    if recent == nil then
        return {}
    end
    for i = 1, #DIRECTIONS do
        local dir = DIRECTIONS[i]
        if signal(view, p, oriented(recent, dir.sign), dir.sign * spot) then
            local action = pick(obs, p, dir.option, dir.sign, RATIONALE .. " " .. dir.label)
            if action == nil then
                return {}
            end
            return { action }
        end
    end
    return {}
end
