--!nonstrict
--[[ ABI v2 IV/RV/PCR/Prior-Day ML Meta-Labeled Nifty Options — Open Slot (09:20-10:30 IST).
Layers frozen Explore-ICIR regime meta-scoring (`atm_iv` -9.25, `overnight_gap_bps` +7.36,
`pcr_oi` +5.06, `prior_day_range_pos` -3.88, `iv_rv_ratio` -3.34, `iv_skew` +2.60) on top of
tight opening-range breakout + confirmation, with continuous conviction sizing for ₹1.5L sleeve.
Parsimonious: 12 parameters. ABI: strategy_actions_luau_v1. ]]

local function finite(v)
    return type(v) == "number" and v == v and v ~= math.huge and v ~= -math.huge
end

local function pnum(raw, k, def)
    local v = rawget(raw, k)
    if finite(v) then return v end
    return def
end

local function clamp(x, lo, hi)
    if x < lo then return lo end
    if x > hi then return hi end
    return x
end

local function sigmoid(z)
    if z >= 30 then return 1.0 end
    if z <= -30 then return 0.0 end
    return 1.0 / (1.0 + math.exp(-z))
end

local function regime_meta_prob(view, spot, dir)
    local z = 0.0
    local atm_iv = view.atm_iv
    if finite(atm_iv) and atm_iv > 0 then
        z -= 0.55 * clamp((atm_iv - 0.145) / 0.045, -2.5, 2.5)
    end
    local iv_rv = view.iv_rv_ratio
    if finite(iv_rv) and iv_rv > 0 then
        z -= 0.35 * clamp((iv_rv - 1.15) / 0.30, -2.5, 2.5)
    end
    local pcr = view.pcr_oi
    if finite(pcr) and pcr > 0 then
        z += 0.35 * clamp((pcr - 0.95) / 0.25, -2.5, 2.5) * (if dir == 1 then 1.0 else -0.4)
    end
    local gap = view.overnight_gap_bps
    if finite(gap) then
        z += 0.40 * clamp(gap / 45.0, -2.5, 2.5) * (if dir == 1 then 1.0 else -0.5)
    end
    local skew = view.iv_skew
    if finite(skew) then
        z += 0.20 * clamp((skew - 0.012) / 0.016, -2.5, 2.5)
    end
    local ph, pl = view.prior_high_paise, view.prior_low_paise
    if finite(ph) and finite(pl) and ph > pl then
        local pos = clamp((spot - pl) / (ph - pl), -0.5, 1.5)
        z -= 0.25 * clamp((pos - 0.5) / 0.35, -2.5, 2.5)
    end
    return sigmoid(z)
end

local function buy(obs, row, p, p_meta, min_prob)
    local key = row.instrument_key
    local q, inst = obs.quotes[key], obs.instruments[key]
    if not q or not inst or not q.ask_paise or not q.bid_paise then return nil end
    local ask, bid, lot, tick = q.ask_paise, q.bid_paise, row.lot_size, inst.tick_paise
    if ask < 4500 or ask > 38000 or bid <= 0 or bid > ask or lot <= 0 or tick <= 0 then return nil end
    if row.quote_age_ms > 2000 or row.affordable_lots < 1 or math.min(q.ask_units, q.bid_units) < lot then return nil end
    local cost = row.round_trip_cost_bps
    if cost <= 0 or cost > 120 or (ask - bid) * 20000 > 80 * (ask + bid) then return nil end
    local limit = nivra.adjust_tick_paise(ask, 40, tick, "up")
    local stop = nivra.adjust_tick_paise(ask, -p.stop_bps, tick, "down")
    local target = nivra.adjust_tick_paise(ask, p.target_bps, tick, "down")
    if stop <= 0 or stop >= bid or (target - limit) * 10000 < 4 * cost * ask then return nil end
    local equity = obs.book.equity_paise
    local budget = equity * obs.sizing.risk_per_trade_bps / 10000
    local one_lot_risk = lot * (limit - stop + ask * (cost + obs.costs.slippage_bps) / 10000)
    if one_lot_risk > 0.95 * budget then return nil end
    if lot * limit > math.min(obs.book.cash_paise, equity * obs.sizing.max_position_bps / 10000) then return nil end
    local flat = nivra.ist_cutoff_ms(obs.at_ms, math.floor(p.flat_minute / 60), p.flat_minute % 60)
    local min_conv = math.min(1.0, one_lot_risk / (0.95 * budget))
    local scaled = clamp((p_meta - min_prob) / math.max(0.05, 0.85 - min_prob), 0.0, 1.0)
    local conv = clamp(min_conv + scaled * (1.0 - min_conv), min_conv, 1.0)
    return {
        instrument_key = key, side = "buy", max_price_paise = limit,
        conviction = conv,
        rationale = "ml_open_regime",
        exit_intent = { stop_paise = stop, target_paise = target, time_ms = math.min(flat, obs.at_ms + p.hold_ms) },
    }
end

local day = nil
local history = {}
local function remember(view, now)
    local slot = now % 6
    local frame = history[slot]
    if not frame or frame.minute ~= now then
        frame = { minute = now, asks = {} }
        history[slot] = frame
    end
    for _, row in ipairs(view.rows) do
        if row.ask_paise and row.ask_paise > 0 then
            frame.asks[row.instrument_key] = row.ask_paise
        end
    end
end

local function confirmed(row, now)
    local ref = 0
    for back = 5, 1, -1 do
        local frame = history[(now - back) % 6]
        if not frame or frame.minute ~= now - back then return false end
        local ask = frame.asks[row.instrument_key]
        if not ask then return false end
        ref = math.max(ref, ask)
    end
    return row.bid_paise and row.bid_paise > ref
end

local signal, peak, signal_at = nil, 0, 0
local function manage(obs)
    local key = signal
    if not key or not obs.positions[key] then
        key = next(obs.positions)
        if not key then return {} end
        signal, peak, signal_at = key, 0, obs.at_ms
    end
    local pos, q, inst = obs.positions[key], obs.quotes[key], obs.instruments[key]
    if not pos or not q or not inst or not q.bid_paise then return {} end
    local p = obs.params
    local gain = q.bid_paise / pos.entry_paise - 1
    peak = math.max(peak, gain)
    local arm = pnum(p, "profit_lock_arm_bps", 1500) / 10000
    local giveback = pnum(p, "profit_lock_giveback_bps", 800) / 10000
    if peak >= arm and gain <= math.max(0.05, peak - giveback) then
        local price = nivra.adjust_tick_paise(q.bid_paise, -80, inst.tick_paise, "down")
        if price > 0 then
            return {{ side = "sell", units = pos.units, instrument_key = key, min_price_paise = price, rationale = "lock" }}
        end
    end
    local age = (obs.at_ms - signal_at) / 60000
    if age >= 12 and gain <= 0 then
        local price = nivra.adjust_tick_paise(q.bid_paise, -80, inst.tick_paise, "down")
        if price > 0 then
            return {{ side = "sell", units = pos.units, instrument_key = key, min_price_paise = price, rationale = "stale" }}
        end
    end
    return {}
end

function on_observation(obs)
    local view, p = obs.options, obs.params
    if not view or view.days_to_expiry < 1 or view.days_to_expiry > 7 or view.spot_age_ms > 2000 then return {} end
    local now = nivra.ist_minute(obs.at_ms)
    local today = nivra.ist_day(obs.at_ms)
    if today ~= day then
        day = today
        history = {}
        signal = nil
    end
    if next(obs.positions) ~= nil then return manage(obs) end
    if now < p.first_entry_minute or now >= p.last_entry_minute - 1 then return {} end
    if view.last_exit_at_ms and nivra.ist_minute(view.last_exit_at_ms) > p.first_entry_minute then return {} end
    remember(view, now)
    local bars, spot = view.spot_bars, view.spot_paise
    local n = #bars
    while n > 0 and bars[n].minute >= now do n -= 1 end
    if n < 16 or bars[n].minute ~= now - 1 or spot <= 0 then return {} end
    if bars[1].minute ~= view.open_minute or bars[n - 15].minute ~= now - 16 then return {} end
    local hi, lo = 0, math.huge
    for i = 1, 10 do
        hi = math.max(hi, bars[i].high_paise)
        lo = math.min(lo, bars[i].low_paise)
    end
    if (hi - lo) * 10000 > p.width_bps * bars[1].open_paise or (spot <= hi and spot >= lo) then return {} end
    local dir = if spot > hi then 1 else -1
    if dir * 10000 * (spot / bars[n - 4].close_paise - 1) <= 8 then return {} end
    local total = 0
    for i = n - 14, n do
        local b, prev = bars[i], bars[i - 1].close_paise
        total += math.max(b.high_paise, prev) - math.min(b.low_paise, prev)
    end
    if dir * (spot - bars[n].close_paise) * 1500 < total * p.expansion_pct then return {} end

    -- ABI v2 ML regime gate
    local max_iv_rv = pnum(p, "max_iv_rv_bps", 14500) / 10000.0
    if finite(view.iv_rv_ratio) and view.iv_rv_ratio > max_iv_rv then return {} end
    local min_prob = pnum(p, "min_prob_bps", 4300) / 10000.0
    local p_meta = regime_meta_prob(view, spot, dir)
    if p_meta < min_prob then return {} end

    local option = if dir == 1 then "CE" else "PE"
    for _, offset in ipairs({ -1, 0, 1, 2 }) do
        for _, row in ipairs(view.rows) do
            if row.option == option and dir * row.offset == offset then
                local action = buy(obs, row, p, p_meta, min_prob)
                if action then
                    if not confirmed(row, now) then return {} end
                    signal, peak, signal_at = row.instrument_key, 0, obs.at_ms
                    return { action }
                end
            end
        end
    end
    return {}
end
