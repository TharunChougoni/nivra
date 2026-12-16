--!nonstrict
local st_day = nil
local prev_held = {}
local pos_meta = {}
local cd_until = {}
local traded_today = {}
local last_gain = {}
local stop_outs = {}
local entries_today = 0
local last_mkt_min = -1
local f_ema, l_ema = 0.0, 0.0
local m_hist = {}
local m_samples = 0
local q_track = {}
local last_q_ts = {}

local function finite(v)
    return type(v) == "number" and v == v and v ~= math.huge and v ~= -math.huge
end

local function pnum(p, k, def)
    local v = tonumber(rawget(p, k))
    if finite(v) then return v end
    return def
end

local function clip(x, lo, hi)
    if x < lo then return lo elseif x > hi then return hi else return x end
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

local function spread_info(obs, key)
    local q = obs.quotes[key]
    if q == nil then return nil, nil, nil, nil, nil, nil end
    local bid, ask = q.bid_paise, q.ask_paise
    if not (finite(bid) and finite(ask)) or bid <= 0 or ask < bid then return nil, nil, nil, nil, nil, nil end
    local sp = (ask - bid) / ((ask + bid) / 2.0) * 10000.0
    local bq, aq = q.bid_units or 0, q.ask_units or 0
    local imb = if (bq + aq) > 0 then ((bq - aq) / (bq + aq)) else 0.0
    local qts = q.at_ms or obs.at_ms
    return sp, ask, bid, imb, bq, qts
end

local function sync_state(obs, cd_ms, stop_cd_ms, loss_exit_bps)
    local at = obs.at_ms
    local day = math.floor((at + 19800000) / 86400000)
    if day ~= st_day then
        st_day = day
        prev_held = {}
        pos_meta = {}
        cd_until = {}
        traded_today = {}
        last_gain = {}
        stop_outs = {}
        entries_today = 0
        last_mkt_min = -1
        f_ema, l_ema = 0.0, 0.0
        m_hist = {}
        m_samples = 0
        q_track = {}
        last_q_ts = {}
    end
    for k in next, prev_held do
        if obs.positions[k] == nil then
            local g = last_gain[k]
            if g ~= nil and g <= loss_exit_bps then
                stop_outs[k] = (stop_outs[k] or 0) + 1
                cd_until[k] = at + stop_cd_ms
            else
                cd_until[k] = at + cd_ms
            end
            prev_held[k] = nil
            pos_meta[k] = nil
            last_gain[k] = nil
        end
    end
    for k, pos in next, obs.positions do
        if prev_held[k] == nil then
            entries_today += 1
            traded_today[k] = (traded_today[k] or 0) + 1
            local meta = pos_meta[k] or {}
            meta.entry_at = at
            meta.peak_g = 0.0
            meta.below_vwap_cnt = 0
            meta.below_def_cnt = 0
            pos_meta[k] = meta
        end
        local q = obs.quotes[k]
        if q ~= nil and finite(q.bid_paise) and q.bid_paise > 0 and pos.entry_paise > 0 then
            last_gain[k] = (q.bid_paise / pos.entry_paise - 1.0) * 10000.0
        end
        prev_held[k] = true
    end
    local cur_m = nivra.ist_minute(at)
    local cur_m_val = nil
    for _, row in obs.prospects do
        local mv, mr = feats(row.features, "move_bps", "market_relative_bps")
        if mv ~= nil then cur_m_val = mv - mr; break end
    end
    if cur_m ~= last_mkt_min and cur_m_val ~= nil then
        last_mkt_min = cur_m
        if m_samples == 0 then
            f_ema = cur_m_val
            l_ema = cur_m_val
        else
            f_ema = 0.40 * cur_m_val + 0.60 * f_ema
            l_ema = 0.12 * cur_m_val + 0.88 * l_ema
        end
        m_samples += 1
        local sg = if cur_m_val > 0 then 1 elseif cur_m_val < 0 then -1 else 0
        table.insert(m_hist, sg)
        if #m_hist > 12 then table.remove(m_hist, 1) end
    end
    return cur_m_val
end

local function market_regime(m_now)
    if m_samples < 12 then return "warmup", 0.0 end
    local s = 0
    for i = 1, #m_hist do s += m_hist[i] end
    local a = s / #m_hist
    if f_ema < -3.0 and f_ema < l_ema - 1.0 and a <= -0.33 then
        return "accel_sell", a
    elseif f_ema >= 0.0 and l_ema >= -0.5 and a >= 0.0 then
        return "supportive", a
    elseif f_ema > l_ema + 1.0 and m_now ~= nil and m_now >= 0.0 then
        return "recovery", a
    else
        return "mixed", a
    end
end

local function make_sell(obs, k, pos, slip_bps, reason)
    local q, inst = obs.quotes[k], obs.instruments[k]
    if q == nil or inst == nil or not finite(q.bid_paise) or q.bid_paise <= 0 or inst.tick_paise <= 0 then return nil end
    local ok, min_p = pcall(nivra.adjust_tick_paise, q.bid_paise, -slip_bps, inst.tick_paise, "down")
    if ok and min_p > 0 then
        return { instrument_key = k, side = "sell", units = pos.units, min_price_paise = min_p, rationale = reason }
    end
    return nil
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
    local exit_ms = math.min(at + (pick.hold_ms or pnum(p, "hold_ms", 4500000)), flat_ms)
    if exit_ms <= at + pnum(p, "min_runway_ms", 1800000) then return nil end
    if pick.meta ~= nil then pos_meta[key] = pick.meta end
    return {
        instrument_key = key,
        side = "buy",
        max_price_paise = max_p,
        conviction = pick.conviction or (pnum(p, "conviction_bps", 8500) / 10000.0),
        rationale = pick.rationale,
        exit_intent = { target_paise = tgt_p, stop_paise = stp_p, time_ms = exit_ms },
    }
end

local function fresh_prospect_map(obs)
    local map = {}
    for _, row in obs.prospects do map[row.key] = row.features end
    return map
end

local function run_challenger(obs, exit_fn, select_fn)
    local p = obs.params
    local at = obs.at_ms
    local m_now = sync_state(
        obs,
        pnum(p, "cooldown_ms", 300000),
        pnum(p, "stop_cooldown_ms", 1800000),
        pnum(p, "loss_exit_bps", -20)
    )
    local regime, a_val = market_regime(m_now)
    local fmap = fresh_prospect_map(obs)
    local actions = exit_fn(obs, p, at, regime, fmap)

    local last = pnum(p, "last_entry_minute", 860)
    if at >= nivra.ist_cutoff_ms(at, math.floor(last / 60), last % 60) then return actions end
    if regime == "accel_sell" or regime == "warmup" then return actions end
    local max_daily = pnum(p, "max_entries_per_day", 0)
    if max_daily > 0 and entries_today >= max_daily then return actions end
    local book = obs.book
    local max_conc = pnum(p, "max_concurrent", 0)
    if (max_conc > 0 and book.open_positions >= max_conc) or book.open_positions >= book.max_positions then return actions end

    local picks = select_fn(obs, p, at, m_now, regime, a_val)
    table.sort(picks, function(a, b)
        if a.score ~= b.score then return a.score > b.score end
        return a.key < b.key
    end)
    local max_sym = pnum(p, "max_per_symbol", 0)
    local max_stops = pnum(p, "max_stop_outs_per_symbol", 0)
    for _, pick in ipairs(picks) do
        if obs.positions[pick.key] ~= nil or obs.instruments[pick.key] == nil then continue end
        if max_sym > 0 and (traded_today[pick.key] or 0) >= max_sym then continue end
        if max_stops > 0 and (stop_outs[pick.key] or 0) >= max_stops then continue end
        if cd_until[pick.key] ~= nil and at < cd_until[pick.key] then continue end
        local act = build_entry(obs, p, pick)
        if act ~= nil then
            table.insert(actions, act)
            break
        end
    end
    return actions
end



local shocks = {}
local function manage_exits(obs, p, at, regime, fmap)
    local out = {}
    for k, pos in next, obs.positions do
        local q = obs.quotes[k]
        if q == nil or not finite(q.bid_paise) or q.bid_paise <= 0 then continue end
        local bid = q.bid_paise
        local m = pos_meta[k] or { entry_at = at, peak_g = 0.0, vwap_p = pos.entry_paise * 1.01 }
        local g = (bid / pos.entry_paise - 1.0) * 10000.0
        if g > (m.peak_g or 0.0) then m.peak_g = g end
        pos_meta[k] = m
        local age = at - (m.entry_at or at)
        local vwap_p = m.vwap_p
        if fmap[k] ~= nil and finite(fmap[k].session_vwap) and fmap[k].session_vwap > 0 then
            vwap_p = fmap[k].session_vwap * 100.0
        end
        local reason = nil
        local trail_arm = pnum(p, "trail_arm_bps", 95)
        local trail_drop = pnum(p, "trail_drop_bps", 35)
        local trail_floor = pnum(p, "trail_floor_bps", 35)
        local cut_ms = pnum(p, "loser_cut_ms", 1500000)
        local cut_bps = pnum(p, "loser_cut_bps", 35)
        if vwap_p ~= nil and vwap_p > 0 and bid >= vwap_p * 1.0030 then
            reason = "vwap target reached"
        elseif m.peak_g >= trail_arm and g <= math.max(trail_floor, m.peak_g - trail_drop) then
            reason = "absorption trailing lock"
        elseif cut_ms > 0 and age >= cut_ms and m.peak_g < 20.0 and g < -cut_bps then
            reason = "failed bounce time stop"
        end
        if reason ~= nil then
            local s = make_sell(obs, k, pos, pnum(p, "exit_slip_bps", 12), reason)
            if s ~= nil then table.insert(out, s) end
        end
    end
    return out
end

local function select_picks(obs, p, at, m_now, regime)
    local picks = {}
    local last_mins = pnum(p, "last_entry_minute", 860) - 555
    local allow_entry = (f_ema >= -1.5 or regime == "recovery")
    for _, row in obs.prospects do
        local key = row.key
        local mins, price, vwap, r, rpos, b, u, v, tv, circ = feats(row.features,
            "minutes_since_open", "price", "session_vwap", "market_relative_bps",
            "range_position", "book_imbalance", "rel_volume_tod", "volatility_bps", "traded_value", "circuit_distance_bps")
        if mins == nil or vwap <= 0 then continue end
        if mins < 30 or mins > math.min(345, last_mins) or price < 100 or price > 4000 or tv < 50000000 or circ < 300 then continue end
        local sp, ask, bid, imb = spread_info(obs, key)
        if sp == nil or sp > pnum(p, "max_spread_bps", 5) then continue end
        local x = (price / vwap - 1.0) * 10000.0
        local sh = shocks[key]
        if sh ~= nil and (at - sh.at) > 300000 then shocks[key] = nil; sh = nil end
        if x >= -240 and x <= -60 and r <= -25 and rpos <= 0.25 and u >= 1.2 and v >= 6 and v <= 35 then
            if sh == nil then sh = { at = at, min_bid = bid }; shocks[key] = sh
            elseif bid < sh.min_bid then sh.min_bid = bid end
        elseif sh ~= nil and bid < sh.min_bid then sh.min_bid = bid end
        if allow_entry and sh ~= nil and (at - sh.at) >= 3000 then
            local reb = (bid / sh.min_bid - 1.0) * 10000.0
            if reb >= 8.0 and imb >= 0.20 and b >= 0.35 and rpos >= 0.15 and x <= -45.0 then
                local s_bps = clip(
                    pnum(p, "stop_base_bps", 38) + pnum(p, "stop_vol_mult", 1.5) * v,
                    pnum(p, "min_stop_bps", 55),
                    pnum(p, "max_stop_bps", 82)
                )
                local t_bps = clip(-0.90 * x, 90.0, 165.0)
                if t_bps >= 1.35 * s_bps then
                    local sc = -0.40 * x - 0.25 * r + 65.0 * imb + 45.0 * b - 1.2 * v
                    table.insert(picks, {
                        key = key, ask = ask, score = sc, target_bps = t_bps, stop_bps = s_bps,
                        hold_ms = 4500000, conviction = 0.85, rationale = "absorption reversal",
                        meta = { vwap_p = vwap * 100.0, v_entry = v },
                    })
                end
            end
        end
    end
    return picks
end
function on_observation(obs) return run_challenger(obs, manage_exits, select_picks) end
