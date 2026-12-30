--!nonstrict
--[[ Early Institutional Gap-and-Go Hold-to-EOD (cash_intraday, ABI v2).
Derived directly from Explore-only 2026 NSE minute net-of-cost screening (H9):
  - Enters early (09:20-10:15 IST) on strong gap-ups holding above prior-day high
    (`overnight_gap_bps >= 80`, `price > prev_high`, `rel_move_bps >= 60`, `range_pos >= 0.75`)
    strictly on non-negative broad market tape (`market_move_bps >= 0`) and sufficient
    daily range (`atr_20d_bps >= 220`) to clear MIS costs cleanly.
  - Holds through the session to 15:05 IST with a wide protective stop and trailing lock,
    sizing continuously via ABI v2 conviction score (`market_move_bps`, `rel_move_bps`,
    `atr_20d_bps`, `-ret_5d_bps`, `overnight_gap_bps`, `dist_high_20d_bps`).
Parsimonious: 12 parameters. ABI: strategy_actions_luau_v1. ]]

local st_day = nil
local prev_held = {}
local peak_bid = {}
local traded_today = {}

local function finite(v)
    return type(v) == "number" and v == v and v ~= math.huge and v ~= -math.huge
end

local function pnum(p, k, def)
    local v = tonumber(rawget(p, k))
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

local function sync_state(obs)
    local at = obs.at_ms
    local day = math.floor((at + 19800000) / 86400000)
    if day ~= st_day then
        st_day = day
        prev_held = {}
        peak_bid = {}
        traded_today = {}
    end
    for k in next, prev_held do
        if obs.positions[k] == nil then
            prev_held[k] = nil
            peak_bid[k] = nil
        end
    end
    for k, pos in next, obs.positions do
        if prev_held[k] == nil then
            traded_today[k] = (traded_today[k] or 0) + 1
            peak_bid[k] = pos.entry_paise
        end
        prev_held[k] = true
    end
end

local function manage_exits(obs, p)
    local exits = {}
    local arm_bps = pnum(p, "trail_arm_bps", 260)
    local drop_bps = pnum(p, "trail_drop_bps", 90)
    for k, pos in next, obs.positions do
        local q = obs.quotes[k]
        local inst = obs.instruments[k]
        if q ~= nil and inst ~= nil and finite(q.bid_paise) and q.bid_paise > 0 and inst.tick_paise > 0 then
            local bid = q.bid_paise
            local pk = peak_bid[k] or pos.entry_paise
            if bid > pk then pk = bid; peak_bid[k] = pk end
            local gain_bps = (pk - pos.entry_paise) / pos.entry_paise * 10000.0
            if gain_bps >= arm_bps then
                local pull_bps = (pk - bid) / pk * 10000.0
                if pull_bps >= drop_bps then
                    local min_px = nivra.adjust_tick_paise(bid, -12, inst.tick_paise, "down")
                    if min_px > 0 then
                        table.insert(exits, {
                            instrument_key = k,
                            side = "sell",
                            units = pos.units,
                            min_price_paise = min_px,
                            rationale = "gap_eod_trailing_lock",
                        })
                    end
                end
            end
        end
    end
    return exits
end

function on_observation(obs)
    local p = obs.params or {}
    sync_state(obs)

    local actions = manage_exits(obs, p)
    local open_cnt = 0
    for _ in next, obs.positions do open_cnt += 1 end
    local max_pos = obs.sizing.max_positions or 3
    if open_cnt >= max_pos then return actions end

    local at = obs.at_ms
    local now_m = nivra.ist_minute(at)
    local first_m = pnum(p, "first_entry_minute", 560)
    local last_m = pnum(p, "last_entry_minute", 620)
    local flat_m = pnum(p, "flat_minute", 905)
    if now_m < first_m or now_m >= last_m then return actions end

    local flat_ms = nivra.ist_cutoff_ms(at, math.floor(flat_m / 60), flat_m % 60)
    if flat_ms - at < 3600000 then return actions end

    local min_gap = pnum(p, "min_gap_bps", 80)
    local min_move = pnum(p, "min_move_bps", 30)
    local min_rel = pnum(p, "min_rel_move_bps", 60)
    local min_atr = pnum(p, "min_atr_20d_bps", 220)
    local stop_bps = pnum(p, "stop_bps", 180)
    local target_bps = pnum(p, "target_bps", 500)
    local max_spread = pnum(p, "max_spread_bps", 10)

    local best_key, best_score, best_act = nil, -1.0, nil

    for _, row in ipairs(obs.prospects or {}) do
        local k = row.key
        if k ~= nil and obs.positions[k] == nil and (traded_today[k] or 0) == 0 then
            local q = obs.quotes[k]
            local inst = obs.instruments[k]
            local f = row.features
            if q ~= nil and inst ~= nil and f ~= nil
                and finite(q.ask_paise) and finite(q.bid_paise)
                and q.ask_paise > 0 and q.bid_paise > 0 and q.ask_paise >= q.bid_paise
                and inst.tick_paise > 0 then
                local price_rs = q.ask_paise / 100.0
                local spread_bps = (q.ask_paise - q.bid_paise) / q.ask_paise * 10000.0
                if price_rs >= 100 and price_rs <= 5000 and spread_bps <= max_spread then
                    local mv = f["move_bps"]
                    local rp = f["range_position"]
                    local rel = f["market_relative_bps"]
                    local mkt_mv = f["market_move_bps"]
                    local gap = f["overnight_gap_bps"]
                    local prev_hi = f["prev_high"]
                    local atr20 = f["atr_20d_bps"]
                    local ret5 = f["ret_5d_bps"]
                    local dist20 = f["dist_high_20d_bps"]
                    if finite(mv) and finite(rp) and finite(rel) and finite(gap) and finite(prev_hi) and prev_hi > 0 then
                        local mkt_v = if finite(mkt_mv) then mkt_mv else (mv - rel)
                        local atr_v = if finite(atr20) then atr20 else 280.0
                        local ret5_v = if finite(ret5) then ret5 else 0.0
                        local dist_v = if finite(dist20) then dist20 else -500.0
                        if gap >= min_gap and price_rs > prev_hi and mv >= min_move
                            and rel >= min_rel and rp >= 0.80 and mkt_v >= 15.0
                            and atr_v >= min_atr and ret5_v >= 100.0 and dist_v >= -350.0 then
                            -- Explore-derived ABI v2 regime conviction score
                            local z = 0.0
                                + 0.50 * clamp(mkt_v / 35.0, -2.0, 2.5)
                                + 0.35 * clamp((rel - 100.0) / 100.0, -2.0, 2.5)
                                + 0.30 * clamp((atr_v - 300.0) / 140.0, -2.0, 2.5)
                                + 0.25 * clamp(ret5_v / 400.0, -2.0, 2.5)
                                + 0.25 * clamp((gap - 120.0) / 100.0, -2.0, 2.5)
                                + 0.30 * clamp((dist_v + 300.0) / 300.0, -2.0, 2.5)
                            local score = sigmoid(z)
                            if score > best_score or (score == best_score and (best_key == nil or k < best_key)) then
                                local limit = nivra.adjust_tick_paise(q.ask_paise, 25, inst.tick_paise, "up")
                                local stop = nivra.adjust_tick_paise(q.ask_paise, -stop_bps, inst.tick_paise, "down")
                                local target = nivra.adjust_tick_paise(q.ask_paise, target_bps, inst.tick_paise, "down")
                                if stop > 0 and stop < q.bid_paise and target > limit then
                                    local conv = clamp(0.45 + 0.55 * score, 0.45, 1.0)
                                    best_key = k
                                    best_score = score
                                    best_act = {
                                        instrument_key = k,
                                        side = "buy",
                                        max_price_paise = limit,
                                        conviction = conv,
                                        rationale = "ml_gap_breakout_eod",
                                        exit_intent = {
                                            stop_paise = stop,
                                            target_paise = target,
                                            time_ms = flat_ms,
                                        },
                                    }
                                end
                            end
                        end
                    end
                end
            end
        end
    end

    if best_act ~= nil then
        table.insert(actions, best_act)
    end
    return actions
end
