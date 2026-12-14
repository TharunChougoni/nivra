--!nonstrict
local function finite(x)
    return type(x) == "number" and x == x and x ~= math.huge and x ~= -math.huge
end

local function pnum(raw, k, def)
    local v = tonumber(rawget(raw, k))
    if finite(v) then return v end
    return def
end

local function build_buy(obs, p, row, stop_bps, target_bps, rationale)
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

    local book, sizing = obs.book, obs.sizing
    local eq, cash = book.equity_paise, book.cash_paise
    local risk_need = lot * (max_p - stop_p) + lot * ask * (c + slip) / 10000
    if risk_need > eq * p.conviction * sizing.risk_per_trade_bps / 10000 * 0.95 then return nil end
    if lot * max_p > math.min(cash, eq * sizing.max_position_bps / 10000) then return nil end

    local at = obs.at_ms
    local flat_ms = nivra.ist_cutoff_ms(at, math.floor(p.flat_minute / 60), p.flat_minute % 60)
    if not finite(flat_ms) then return nil end
    local exit_ms = math.min(at + p.hold_ms, flat_ms)
    if exit_ms <= at + 60000 then return nil end
    return {
        instrument_key = key,
        side = "buy",
        max_price_paise = max_p,
        conviction = p.conviction,
        rationale = rationale,
        exit_intent = { target_paise = tgt_p, stop_paise = stop_p, time_ms = exit_ms },
    }
end

local function pick_itm(obs, p, opt_code, sign, stop_bps, target_bps, rationale)
    local rows = obs.options.rows
    if type(rows) ~= "table" then return nil end
    local order = { -1, -2, 0 }
    for _, want_k in ipairs(order) do
        if want_k >= -p.max_itm and want_k <= p.max_otm then
            for i = 1, #rows do
                local row = rows[i]
                if row.option == opt_code and sign * row.offset == want_k then
                    local act = build_buy(obs, p, row, stop_bps, target_bps, rationale)
                    if act ~= nil then return act end
                end
            end
        end
    end
    return nil
end

local function collect_bars(view, now_m)
    local bars = view.spot_bars
    if type(bars) ~= "table" then return nil, 0 end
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

local function base_params(raw, d_first, d_last, d_stop, d_tgt, d_hold)
    return {
        first_min = pnum(raw, "first_entry_minute", d_first),
        last_min = pnum(raw, "last_entry_minute", d_last),
        flat_minute = pnum(raw, "flat_minute", 915),
        stop_bps = pnum(raw, "stop_bps", d_stop),
        target_bps = pnum(raw, "target_bps", d_tgt),
        hold_ms = pnum(raw, "hold_ms", d_hold),
        headroom_bps = pnum(raw, "headroom_bps", 40),
        min_prem = pnum(raw, "min_premium_paise", 6000),
        max_prem = pnum(raw, "max_premium_paise", 28000),
        max_spread_bps = pnum(raw, "max_spread_bps", 80),
        max_cost_bps = pnum(raw, "max_cost_bps", 120),
        edge_margin = pnum(raw, "edge_margin", 4),
        min_depth_lots = pnum(raw, "min_depth_lots", 1),
        min_dte = pnum(raw, "min_days_to_expiry", 1),
        max_entries = pnum(raw, "max_entries_per_day", 1),
        cooldown_ms = pnum(raw, "cooldown_ms", 1800000),
        max_itm = pnum(raw, "max_itm_strikes", 3),
        max_otm = pnum(raw, "max_otm_strikes", 0),
        conviction = pnum(raw, "conviction_bps", 10000) / 10000.0,
    }
end

local function can_trade(obs, p)
    local at = obs.at_ms
    local now_m = nivra.ist_minute(at)
    local view = obs.options
    if now_m < p.first_min or now_m >= p.last_min then return nil end
    if view.days_to_expiry < p.min_dte or view.entries_today >= p.max_entries then return nil end
    if next(obs.positions) ~= nil or obs.book.open_positions >= obs.book.max_positions then return nil end
    if type(view.last_exit_at_ms) == "number" and (at - view.last_exit_at_ms) < p.cooldown_ms then return nil end
    local spot = view.spot_paise
    if not finite(spot) or spot <= 0 then return nil end
    return now_m, view, spot
end


function on_observation(obs)
    if type(obs) ~= "table" or type(obs.options) ~= "table" then return {} end
    local raw = rawget(obs, "params")
    if type(raw) ~= "table" then return {} end
    local p = base_params(raw, 645, 780, 2200, 4000, 2100000)
    local min_r15 = pnum(raw, "min_r15_bps", 15)
    local min_r3 = pnum(raw, "min_r3_bps", 6)

    local now_m, view, spot = can_trade(obs, p)
    if now_m == nil then return {} end
    local done, typ_sum = collect_bars(view, now_m)
    if done == nil or #done < 35 then return {} end
    local n = #done
    local last = done[n]
    if last.m < now_m - 1 then return {} end
    local avg = typ_sum / n

    local hi30, lo30 = done[n - 30].h, done[n - 30].l
    for k = n - 30, n - 1 do
        if done[k].h > hi30 then hi30 = done[k].h end
        if done[k].l < lo30 then lo30 = done[k].l end
    end
    local r15 = 10000.0 * (last.c / done[n - 15].c - 1.0)
    local r3 = 10000.0 * (last.c / done[n - 3].c - 1.0)
    local rng = last.h - last.l
    if rng <= 0 then return {} end

    if last.c > hi30 and spot >= last.c and r15 >= min_r15 and r3 >= min_r3 and (last.c - last.l) / rng >= 0.65 and spot > avg then
        local act = pick_itm(obs, p, "CE", 1, p.stop_bps, p.target_bps, "nifty midday breakout CE")
        if act ~= nil then return { act } end
    elseif last.c < lo30 and spot <= last.c and r15 <= -min_r15 and r3 <= -min_r3 and (last.h - last.c) / rng >= 0.65 and spot < avg then
        local act = pick_itm(obs, p, "PE", -1, p.stop_bps, p.target_bps, "nifty midday breakout PE")
        if act ~= nil then return { act } end
    end
    return {}
end
