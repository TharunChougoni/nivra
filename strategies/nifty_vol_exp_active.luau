--!nonstrict
local st_day = nil
local pos_meta = {}
local chain_hist = {}

local function finite(x)
    return type(x) == "number" and x == x and x ~= math.huge and x ~= -math.huge
end

local function pnum(raw, k, def)
    local v = tonumber(rawget(raw, k))
    if finite(v) then return v end
    return def
end

local function sync_opt_day(obs)
    local at = obs.at_ms
    local day = math.floor((at + 19800000) / 86400000)
    if day ~= st_day then
        st_day = day
        pos_meta = {}
        chain_hist = {}
    end
    for k in next, pos_meta do
        if obs.positions[k] == nil then pos_meta[k] = nil end
    end
end

local function make_opt_sell(obs, k, pos, rationale)
    local q, inst = obs.quotes[k], obs.instruments[k]
    if type(q) ~= "table" or type(inst) ~= "table" then return nil end
    local bid, tick = q.bid_paise, inst.tick_paise
    if not (finite(bid) and finite(tick)) or bid <= 0 or tick <= 0 then return nil end
    local ok, min_p = pcall(nivra.adjust_tick_paise, bid, -80, tick, "down")
    if ok and min_p > 0 then
        return { instrument_key = k, side = "sell", units = pos.units, min_price_paise = min_p, rationale = rationale }
    end
    return nil
end

local function build_buy(obs, p, row, stop_bps, target_bps, rationale, meta)
    local key = row.instrument_key
    local q, inst = obs.quotes[key], obs.instruments[key]
    if type(q) ~= "table" or type(inst) ~= "table" then return nil end
    local bid, ask, tick = q.bid_paise, q.ask_paise, inst.tick_paise
    if not (finite(bid) and finite(ask) and finite(tick)) then return nil end
    if bid <= 0 or ask < bid or tick <= 0 then return nil end
    local lot = row.lot_size
    if not finite(lot) or lot <= 0 then return nil end
    if ask < p.min_prem or ask > p.max_prem then return nil end
    if (ask - bid) * 20000 > p.max_spread_bps * (ask + bid) then return nil end
    if math.min(q.bid_units, q.ask_units) < p.min_depth_lots * lot then return nil end
    if not finite(row.affordable_lots) or row.affordable_lots < 1 then return nil end
    local c = row.round_trip_cost_bps
    if not finite(c) or c <= 0 or c > p.max_cost_bps then return nil end
    local slip = obs.costs.slippage_bps or 5

    local ok_m, max_p = pcall(nivra.adjust_tick_paise, ask, p.headroom_bps, tick, "up")
    local ok_s, stop_p = pcall(nivra.adjust_tick_paise, ask, -stop_bps, tick, "down")
    local ok_g, tgt_p = pcall(nivra.adjust_tick_paise, ask, target_bps, tick, "down")
    if not (ok_m and ok_s and ok_g) then return nil end
    if not (stop_p > 0 and stop_p < bid and tgt_p > max_p) then return nil end
    if (tgt_p - max_p) * 10000 < p.edge_margin * c * ask then return nil end

    -- Conviction-aware dynamic eligibility precheck (matches sleeve.rs!)
    local book, sizing = obs.book, obs.sizing
    local eq, cash = book.equity_paise, book.cash_paise
    local risk_need = lot * (max_p - stop_p) + lot * ask * (c + slip) / 10000.0
    if risk_need > eq * p.conviction * sizing.risk_per_trade_bps / 10000.0 * 0.95 then return nil end
    if lot * max_p > math.min(cash, eq * sizing.max_position_bps / 10000.0) * 0.985 then return nil end

    local at = obs.at_ms
    local flat_ms = nivra.ist_cutoff_ms(at, math.floor(p.flat_minute / 60), p.flat_minute % 60)
    if not finite(flat_ms) then return nil end
    local exit_ms = math.min(at + p.hold_ms, flat_ms)
    if exit_ms <= at + 60000 then return nil end
    if meta ~= nil then
        meta.entry_at = at
        meta.peak_g = 0.0
        pos_meta[key] = meta
    end
    return {
        instrument_key = key,
        side = "buy",
        max_price_paise = max_p,
        conviction = p.conviction,
        rationale = rationale,
        exit_intent = { target_paise = tgt_p, stop_paise = stop_p, time_ms = exit_ms },
    }
end

local function pick_order(obs, p, opt_code, sign, order, stop_bps, target_bps, rationale, meta, extra_fn)
    local rows = obs.options.rows
    if type(rows) ~= "table" then return nil end
    for _, want_k in ipairs(order) do
        for i = 1, #rows do
            local row = rows[i]
            if row.option == opt_code and sign * row.offset == want_k then
                if extra_fn == nil or extra_fn(row) then
                    local act = build_buy(obs, p, row, stop_bps, target_bps, rationale, meta)
                    if act ~= nil then return act end
                end
            end
        end
    end
    return nil
end

local function collect_bars(view, now_m)
    local bars = view.spot_bars
    if type(bars) ~= "table" then return nil, 0.0 end
    local done = {}
    local typ_sum = 0.0
    for i = 1, #bars do
        local b = bars[i]
        if b.minute >= view.open_minute and b.minute < now_m then
            local o, h, l, c = b.open_paise, b.high_paise, b.low_paise, b.close_paise
            if o > 0 and h > 0 and l > 0 and c > 0 then
                typ_sum += (h + l + c) / 3.0
                local prev_c = if #done > 0 then done[#done].c else o
                local tr = math.max(h - l, math.abs(h - prev_c), math.abs(l - prev_c))
                table.insert(done, { m = b.minute, o = o, h = h, l = l, c = c, tr = tr })
            end
        end
    end
    return done, typ_sum
end

local function avg_tr(done, a, b)
    local s, cnt = 0.0, 0
    for k = math.max(1, a), math.min(#done, b) do s += done[k].tr; cnt += 1 end
    return if cnt > 0 then (s / cnt) else 0.0
end

local function er_window(done, n, j)
    if n <= j then return 0.0 end
    local path = 0.0
    for k = n - j + 1, n do path += math.abs(done[k].c - done[k - 1].c) end
    return if path > 0 then (math.abs(done[n].c - done[n - j].c) / path) else 0.0
end

local function base_params(raw, d_first, d_last, d_flat, d_stop, d_tgt, d_hold, d_conv)
    return {
        first_min = pnum(raw, "first_entry_minute", d_first),
        last_min = pnum(raw, "last_entry_minute", d_last),
        flat_minute = pnum(raw, "flat_minute", d_flat),
        stop_bps = pnum(raw, "stop_bps", d_stop),
        target_bps = pnum(raw, "target_bps", d_tgt),
        hold_ms = pnum(raw, "hold_ms", d_hold),
        headroom_bps = pnum(raw, "headroom_bps", 50),
        min_prem = pnum(raw, "min_premium_paise", 4000),
        max_prem = pnum(raw, "max_premium_paise", 40000),
        max_spread_bps = pnum(raw, "max_spread_bps", 85),
        max_cost_bps = pnum(raw, "max_cost_bps", 155),
        edge_margin = pnum(raw, "edge_margin", 4),
        min_depth_lots = pnum(raw, "min_depth_lots", 1),
        min_dte = pnum(raw, "min_days_to_expiry", 1),
        max_entries = pnum(raw, "max_entries_per_day", 1),
        conviction = pnum(raw, "conviction_bps", d_conv) / 10000.0,
    }
end

local function can_enter(obs, p, now_m)
    local view = obs.options
    if now_m < p.first_min or now_m > p.last_min then return false end
    if view.expiry_day or view.days_to_expiry < p.min_dte or view.entries_today >= p.max_entries then return false end
    if next(obs.positions) ~= nil or obs.book.open_positions >= obs.book.max_positions then return false end
    return true
end


function on_observation(obs)
    if type(obs) ~= "table" or type(obs.options) ~= "table" then return {} end
    local raw = rawget(obs, "params")
    if type(raw) ~= "table" then return {} end
    sync_opt_day(obs)
    local p = base_params(raw, 585, 875, 915, 2400, 4600, 2100000, 10000)
    local at = obs.at_ms
    local now_m = nivra.ist_minute(at)
    local view = obs.options
    local spot = view.spot_paise
    if not finite(spot) or spot <= 0 then return {} end

    local exits = {}
    for k, pos in next, obs.positions do
        local q = obs.quotes[k]
        local m = pos_meta[k]
        if q ~= nil and finite(q.bid_paise) and q.bid_paise > 0 and m ~= nil then
            local g = (q.bid_paise / pos.entry_paise - 1.0) * 10000.0
            if g > m.peak_g then m.peak_g = g end
            if m.peak_g >= 2000.0 and g <= math.max(500.0, m.peak_g - 900.0) then
                local s = make_opt_sell(obs, k, pos, "vol expansion trailing lock")
                if s ~= nil then table.insert(exits, s) end
            end
        end
    end
    if #exits > 0 or not can_enter(obs, p, now_m) then return exits end
    local done, typ_sum = collect_bars(view, now_m)
    if done == nil or #done < 26 then return {} end
    local n = #done
    local last = done[n]
    if last.m < now_m - 1 then return {} end
    local avg = typ_sum / n
    local tr_old = avg_tr(done, n - 24, n - 5)
    local tr_new = avg_tr(done, n - 4, n)
    if tr_old <= 0 or tr_new < 1.55 * tr_old then return {} end
    local r5 = 10000.0 * (last.c / done[n - 5].c - 1.0)
    local r15 = 10000.0 * (last.c / done[n - 15].c - 1.0)
    if r5 >= 20.0 and r15 >= 25.0 and spot > avg and last.c > last.o then
        local act = pick_order(obs, p, "CE", 1, { -1, 0, 1, 2, -2, -3 }, p.stop_bps, p.target_bps, "vol expansion active CE", { dir = 1 })
        if act ~= nil then return { act } end
    elseif r5 <= -20.0 and r15 <= -25.0 and spot < avg and last.c < last.o then
        local act = pick_order(obs, p, "PE", -1, { -1, 0, 1, 2, -2, -3 }, p.stop_bps, p.target_bps, "vol expansion active PE", { dir = -1 })
        if act ~= nil then return { act } end
    end
    return {}
end
