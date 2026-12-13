--!nonstrict
local st_day = nil
local prev_held = {}
local entry_at = {}
local peak_bid = {}
local cd_until = {}
local traded_today = {}
local entries_today = 0
local last_mkt_min = -1
local mkt_ema = 0.0
local mkt_samples = 0

local function finite(v)
    return type(v) == "number" and v == v and v ~= math.huge and v ~= -math.huge
end

local function pnum(p, k, def)
    local v = tonumber(rawget(p, k))
    if finite(v) then return v end
    return def
end

local function feats(f, ...)
    local out = table.create(select("#", ...))
    for i, name in { ... } do
        local v = f[name]
        if not finite(v) then return nil end
        out[i] = v
    end
    return table.unpack(out)
end

local function sync_state(obs, cd_ms)
    local at = obs.at_ms
    local day = math.floor((at + 19800000) / 86400000)
    if day ~= st_day then
        st_day = day
        prev_held = {}
        entry_at = {}
        peak_bid = {}
        cd_until = {}
        traded_today = {}
        entries_today = 0
        last_mkt_min = -1
        mkt_ema = 0.0
        mkt_samples = 0
    end
    for k in next, prev_held do
        if obs.positions[k] == nil then
            cd_until[k] = at + cd_ms
            prev_held[k] = nil
            entry_at[k] = nil
            peak_bid[k] = nil
        end
    end
    for k, pos in next, obs.positions do
        if prev_held[k] == nil then
            entries_today += 1
            traded_today[k] = (traded_today[k] or 0) + 1
            entry_at[k] = at
            peak_bid[k] = pos.entry_paise
        end
        prev_held[k] = true
    end
    -- Update broad-universe market median EMA once per IST minute (unbiased by promotion order!)
    local cur_m = nivra.ist_minute(at)
    if cur_m ~= last_mkt_min then
        for _, row in obs.prospects do
            local mv, mr = feats(row.features, "move_bps", "market_relative_bps")
            if mv ~= nil then
                local m = mv - mr
                if mkt_samples == 0 then mkt_ema = m else mkt_ema = 0.85 * mkt_ema + 0.15 * m end
                mkt_samples += 1
                last_mkt_min = cur_m
                break
            end
        end
    end
end

local function manage_exits(obs, p)
    local exits = {}
    local at = obs.at_ms
    local arm_bps = pnum(p, "trail_arm_bps", 125)
    local drop_bps = pnum(p, "trail_drop_bps", 45)
    local cut_ms = pnum(p, "loser_cut_ms", 1800000)
    local cut_bps = pnum(p, "loser_cut_bps", 35)
    local slip_bps = pnum(p, "exit_slip_bps", 12)
    for k, pos in next, obs.positions do
        local q = obs.quotes[k]
        local inst = obs.instruments[k]
        if q ~= nil and inst ~= nil and finite(q.bid_paise) and q.bid_paise > 0 and inst.tick_paise > 0 then
            local bid = q.bid_paise
            local pk = peak_bid[k] or pos.entry_paise
            if bid > pk then pk = bid; peak_bid[k] = pk end
            local gain_bps = (pk - pos.entry_paise) / pos.entry_paise * 10000.0
            local cur_bps = (bid - pos.entry_paise) / pos.entry_paise * 10000.0
            local age = at - (entry_at[k] or at)
            local reason = nil
            if gain_bps >= arm_bps then
                local pull_bps = (pk - bid) / pk * 10000.0
                if pull_bps >= drop_bps then reason = "trailing profit lock" end
            elseif cut_ms > 0 and age >= cut_ms and cur_bps <= -cut_bps then
                reason = "underwater time stop"
            end
            if reason ~= nil then
                local ok, min_p = pcall(nivra.adjust_tick_paise, bid, -slip_bps, inst.tick_paise, "down")
                if ok and min_p > 0 then
                    table.insert(exits, {
                        instrument_key = k,
                        side = "sell",
                        units = pos.units,
                        min_price_paise = min_p,
                        rationale = reason,
                    })
                end
            end
        end
    end
    return exits
end

local function spread_info(obs, key)
    local q = obs.quotes[key]
    if q == nil then return nil, nil, nil, nil end
    local bid, ask = q.bid_paise, q.ask_paise
    if not (finite(bid) and finite(ask)) or bid <= 0 or ask < bid then return nil, nil, nil, nil end
    local sp = (ask - bid) / ((ask + bid) / 2.0) * 10000.0
    local bq, aq = q.bid_units or 0, q.ask_units or 0
    local timb = if (bq + aq) > 0 then ((bq - aq) / (bq + aq)) else 0.0
    return sp, ask, bid, timb
end

local function build_entry(obs, p, pick)
    local key, ask = pick.key, pick.ask
    local q, inst = obs.quotes[key], obs.instruments[key]
    if q == nil or inst == nil then return nil end
    local bid, tick = q.bid_paise, inst.tick_paise
    if not (finite(bid) and finite(tick)) or bid <= 0 or tick <= 0 then return nil end
    local ok_m, max_p = pcall(nivra.adjust_tick_paise, ask, pnum(p, "headroom_bps", 6), tick, "up")
    local ok_g, tgt_p = pcall(nivra.adjust_tick_paise, ask, pick.target_bps, tick, "down")
    local ok_s, stp_p = pcall(nivra.adjust_tick_paise, ask, -pick.stop_bps, tick, "down")
    if not (ok_m and ok_g and ok_s) then return nil end
    if not (stp_p > 0 and stp_p < bid and tgt_p > max_p) then return nil end
    local at = obs.at_ms
    local flat = pnum(p, "flat_minute", 905)
    local flat_ms = nivra.ist_cutoff_ms(at, math.floor(flat / 60), flat % 60)
    local exit_ms = math.min(at + pnum(p, "hold_ms", 9000000), flat_ms)
    if exit_ms <= at + 300000 then return nil end
    return {
        instrument_key = key,
        side = "buy",
        max_price_paise = max_p,
        conviction = pnum(p, "conviction_bps", 9000) / 10000.0,
        rationale = pick.rationale,
        exit_intent = { target_paise = tgt_p, stop_paise = stp_p, time_ms = exit_ms },
    }
end

local function market_move(obs)
    for _, row in obs.prospects do
        local mv, mr = feats(row.features, "move_bps", "market_relative_bps")
        if mv ~= nil then return mv - mr end
    end
    return nil
end

local function run_strategy(obs, select_fn)
    local p = obs.params
    local at = obs.at_ms
    local cd_ms = pnum(p, "cooldown_ms", 3600000)
    sync_state(obs, cd_ms)
    local actions = manage_exits(obs, p)
    local last = pnum(p, "last_entry_minute", 865)
    if at >= nivra.ist_cutoff_ms(at, math.floor(last / 60), last % 60) then return actions end
    local max_daily = pnum(p, "max_entries_per_day", 2)
    if entries_today >= max_daily then return actions end
    local book = obs.book
    -- Daily soft loss guard: pause new entries if already down > 0.7% today
    if book.realised_today_paise < -book.equity_paise * 0.007 then return actions end
    local slots = book.max_positions - book.open_positions
    if slots <= 0 then return actions end

    local mkt = market_move(obs)
    local picks = select_fn(obs, p, at, mkt, mkt_ema)
    table.sort(picks, function(a, b)
        if a.score ~= b.score then return a.score > b.score end
        return a.key < b.key
    end)
    local max_sym = pnum(p, "max_per_symbol", 1)
    local added = 0
    for _, pick in ipairs(picks) do
        if slots <= 0 or added >= 1 then break end
        if obs.positions[pick.key] ~= nil or obs.instruments[pick.key] == nil then continue end
        if (traded_today[pick.key] or 0) >= max_sym then continue end
        if cd_until[pick.key] ~= nil and at < cd_until[pick.key] then continue end
        local act = build_entry(obs, p, pick)
        if act ~= nil then
            table.insert(actions, act)
            slots -= 1
            added += 1
        end
    end
    return actions
end



local function select_picks(obs, p, at, mkt, mema)
    if (mkt ~= nil and mkt < -2) or mema < -2 then return {} end
    local picks = {}
    for _, row in obs.prospects do
        local key = row.key
        local mins, price, vwap, move, mrel, rpos, bimb, rvol, vol, tv, circ = feats(row.features,
            "minutes_since_open", "price", "session_vwap", "move_bps", "market_relative_bps",
            "range_position", "book_imbalance", "rel_volume_tod", "volatility_bps", "traded_value", "circuit_distance_bps")
        if mins == nil or vwap <= 0 then continue end
        if mins < 20 or mins > 120 or price < 100 or price > 5000 or tv < 70000000 or circ < 300 then continue end
        local vwap_bps = (price / vwap - 1.0) * 10000.0
        if vwap_bps < 25 or vwap_bps > 150 or move < 40 or rpos < 0.80 or bimb < 0.28 or rvol < 2.2 or vol > 35 then continue end
        local sp, ask, _, timb = spread_info(obs, key)
        if sp == nil or sp > 5 or timb < 0.10 then continue end
        table.insert(picks, { key = key, ask = ask, score = rvol * 30 + move * 0.5 + bimb * 60, target_bps = 220, stop_bps = 85, rationale = "gap hold volume leader" })
    end
    return picks
end
function on_observation(obs) return run_strategy(obs, select_picks) end
