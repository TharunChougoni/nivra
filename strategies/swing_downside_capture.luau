--!nonstrict
--[[ Defensive downside-capture trend (S2). Selects liquid uptrending NSE names
with low downside capture (DC) during market down-days and low downside
semivolatility (DS), combined with 60-day return. Slow 15-session review cycle
and wide retention band keep CNC delivery turnover very low. Warmup <= 81 bars.
ABI: archive_bars_luau_v1. ]]

local HIST = 85

local function finite(x)
    return type(x) == "number" and x == x and x ~= math.huge and x ~= -math.huge
end

local function pnum(p, k, def)
    local v = tonumber(rawget(p, k))
    if finite(v) then
        return v
    end
    return def
end

local function ring_new()
    return {
        c = table.create(HIST, 0),
        r = table.create(HIST, 0),
        tr = table.create(HIST, 0),
        tv = table.create(HIST, 0),
        s = table.create(HIST, 0),
        n = 0,
        idx = 0,
        sum40 = 0.0,
        sum60 = 0.0,
        sum20tr = 0.0,
        sum20tv = 0.0,
        ma40_ring = table.create(12, 0),
        ma40_idx = 0,
        ma40_n = 0,
    }
end

local function ring_at(arr, idx, age)
    return arr[((idx - age - 1) % HIST) + 1]
end

local function ring_push(st, h, l, c, v, sess)
    local prev_c = if st.n > 0 then st.c[st.idx] else nil
    local idx = (st.idx % HIST) + 1
    local tr = h - l
    local ret = 0.0
    if prev_c ~= nil and prev_c > 0 then
        local tr2 = math.abs(h - prev_c)
        local tr3 = math.abs(l - prev_c)
        if tr2 > tr then tr = tr2 end
        if tr3 > tr then tr = tr3 end
        ret = math.log(c / prev_c)
    end
    local tv = (c * v) / 100.0
    if st.n >= 40 then st.sum40 -= ring_at(st.c, st.idx, 39) end
    if st.n >= 60 then st.sum60 -= ring_at(st.c, st.idx, 59) end
    if st.n >= 20 then
        st.sum20tr -= ring_at(st.tr, st.idx, 19)
        st.sum20tv -= ring_at(st.tv, st.idx, 19)
    end
    st.idx = idx
    st.n += 1
    st.c[idx] = c
    st.r[idx] = ret
    st.tr[idx] = tr
    st.tv[idx] = tv
    st.s[idx] = sess
    st.sum40 += c
    st.sum60 += c
    st.sum20tr += tr
    st.sum20tv += tv
    if st.n >= 40 then
        local m_idx = (st.ma40_idx % 12) + 1
        st.ma40_idx = m_idx
        st.ma40_n += 1
        st.ma40_ring[m_idx] = st.sum40 / 40.0
    end
    return ret
end

local function percentile_map(items)
    local n = #items
    local out = {}
    if n == 0 then return out end
    if n == 1 then out[items[1].id] = 1.0; return out end
    table.sort(items, function(a, b)
        if a.v ~= b.v then return a.v < b.v end
        return a.id < b.id
    end)
    local d = n - 1
    for i = 1, n do out[items[i].id] = (i - 1) / d end
    return out
end

function on_bars(at_ms, split, bars, execution, params, state)
    local out = {}
    if type(bars) ~= "table" or type(state) ~= "table" then return out end
    local p = {
        slots = pnum(params, "slots", 5),
        dc_win = pnum(params, "dc_win", 60),
        dc_max = pnum(params, "dc_max_bps", 8500) / 10000.0,
        dc_exit = pnum(params, "dc_exit_bps", 11500) / 10000.0,
        breadth_min = pnum(params, "breadth_min_bps", 3200) / 10000.0,
        breadth_exit = pnum(params, "breadth_exit_bps", 2200) / 10000.0,
        enter_rank = pnum(params, "enter_rank", 8),
        retain_rank = pnum(params, "retain_rank", 25),
        review_every = pnum(params, "review_every", 15),
        min_hold = pnum(params, "min_hold", 25),
        ma_buf_atr = pnum(params, "ma_buf_atr_bps", 120) / 100.0,
        max_weight = pnum(params, "max_weight_bps", 2300) / 10000.0,
        base_weight = pnum(params, "base_weight_bps", 1900) / 10000.0,
        target_natr = pnum(params, "target_natr_bps", 220) / 10000.0,
        min_price = pnum(params, "min_price_rupees", 75) * 100,
        min_adv = pnum(params, "min_adv_rupees", 50000000),
        max_gap = pnum(params, "max_gap_bps", 2500) / 10000.0,
        dd_half = pnum(params, "dd_half_bps", 800) / 10000.0,
        dd_flat = pnum(params, "dd_flat_bps", 1200) / 10000.0,
        dd_pause = pnum(params, "dd_pause", 10),
        sale_credit = pnum(params, "sale_credit_bps", 7800) / 10000.0,
    }

    if execution ~= false and execution.reset then
        if state.last_at ~= nil and at_ms < state.last_at then
            state.rings = nil
            state.mkt = nil
            state.sess = 0
        end
        state.pos = {}
        state.peak_eq = 0.0
        state.dd_state = "full"
        state.pause_left = 0
        state.review_cd = 0
        state.pending_sell = {}
    end
    state.last_at = at_ms
    if state.rings == nil then
        state.rings = {}
        state.mkt = {}
        state.sess = 0
        state.pos = {}
        state.peak_eq = 0.0
        state.dd_state = "full"
        state.pause_left = 0
        state.review_cd = 0
        state.pending_sell = {}
    end

    state.sess += 1
    local sess = state.sess
    local rings = state.rings
    local today = {}
    local jumped = {}
    local mkt_rets = {}
    local ids, opens, highs, lows, closes, vols =
        bars.id, bars.open_paise, bars.high_paise, bars.low_paise, bars.close_paise, bars.volume

    for i = 1, bars.len do
        local id = ids[i]
        local o, h, l, c, v = opens[i], highs[i], lows[i], closes[i], vols[i]
        today[id] = c
        local st = rings[id]
        if st ~= nil and st.n > 0 then
            local prev_c = st.c[st.idx]
            if o <= 0 or c <= 0 or prev_c <= 0 or math.abs(o / prev_c - 1.0) > p.max_gap then
                st = nil
                jumped[id] = true
            end
        end
        if st == nil then
            st = ring_new()
            rings[id] = st
        end
        local had_prev = (st.n >= 1 and st.s[st.idx] == sess - 1)
        local ret = ring_push(st, h, l, c, v, sess)
        if had_prev and c >= p.min_price and (c * v) / 100.0 >= p.min_adv * 0.5 then
            table.insert(mkt_rets, ret)
        end
    end

    local m_t = 0.0
    if #mkt_rets >= 30 then
        table.sort(mkt_rets)
        local mid = math.floor((#mkt_rets + 1) / 2)
        m_t = mkt_rets[mid]
    end
    state.mkt[sess] = m_t
    if sess > HIST + 5 then
        state.mkt[sess - HIST - 5] = nil
    end

    local held = {}
    local cash = 0.0
    if execution ~= false then
        cash = execution.cash_paise
        for _, id in ipairs(nivra.sorted_keys(execution.held)) do
            held[id] = execution.held[id]
        end
    end

    local eq = cash
    for id, units in next, held do
        local st = rings[id]
        local c = today[id] or (st and st.n > 0 and st.c[st.idx]) or 0
        eq += units * c
        local meta = state.pos[id]
        if meta == nil then
            meta = { age = 0 }
            state.pos[id] = meta
        end
        if today[id] ~= nil then meta.age += 1 end
    end
    for id in next, state.pos do
        if held[id] == nil then state.pos[id] = nil end
    end
    for id in next, state.pending_sell do
        if held[id] == nil then state.pending_sell[id] = nil end
    end

    if eq > state.peak_eq then state.peak_eq = eq end
    local dd = if state.peak_eq > 0 then (1.0 - eq / state.peak_eq) else 0.0

    -- Compute breadth B_40 and downside-capture stats
    local b_total, b_above = 0, 0
    local cand_ids = {}
    local raw_dc, raw_ds, raw_r60 = {}, {}, {}
    local dc_map, natr_map = {}, {}
    local mkt = state.mkt
    local win = p.dc_win
    local need = math.max(win + 2, 62)

    for i = 1, bars.len do
        local id = ids[i]
        local st = rings[id]
        if st ~= nil and st.n >= 40 then
            local c = st.c[st.idx]
            local adv = st.sum20tv / 20.0
            if c >= p.min_price and adv >= p.min_adv then
                b_total += 1
                local ma40 = st.sum40 / 40.0
                if c > ma40 then b_above += 1 end
                if st.n >= need and st.ma40_n >= 11 then
                    local down_cnt = 0
                    local sum_m_down = 0.0
                    local sum_r_down = 0.0
                    local sum_ds2 = 0.0
                    for k = 0, win - 1 do
                        local rk = ring_at(st.r, st.idx, k)
                        local sk = ring_at(st.s, st.idx, k)
                        local mk = mkt[sk]
                        if mk ~= nil and mk < 0 then
                            down_cnt += 1
                            sum_m_down += mk
                            if rk < 0 then sum_r_down += rk end
                        end
                        if rk < 0 then sum_ds2 += rk * rk end
                    end
                    if down_cnt >= 12 and sum_m_down < -1e-6 then
                        local dc = sum_r_down / sum_m_down
                        dc_map[id] = dc
                        local ds = math.sqrt(sum_ds2 / win)
                        local ma60 = st.sum60 / 60.0
                        local ma40_prev = st.ma40_ring[((st.ma40_idx - 11) % 12) + 1]
                        local c60 = ring_at(st.c, st.idx, 60)
                        local r60 = if c60 > 0 then math.log(c / c60) else -1.0
                        local natr = (st.sum20tr / 20.0) / c
                        natr_map[id] = natr
                        if c > ma60 and ma40 > ma40_prev and r60 > 0 and dc < p.dc_max then
                            table.insert(cand_ids, id)
                            table.insert(raw_dc, { id = id, v = -dc })
                            table.insert(raw_ds, { id = id, v = -ds })
                            table.insert(raw_r60, { id = id, v = r60 })
                        end
                    end
                end
            end
        end
    end

    local breadth = if b_total >= 100 then (b_above / b_total) else 0.0
    if state.pause_left > 0 then state.pause_left -= 1 end
    local force_flat = false
    if state.dd_state == "flat" then
        if state.pause_left == 0 and breadth >= p.breadth_min then
            state.dd_state = "half"
            state.peak_eq = eq
        else
            force_flat = true
        end
    elseif dd >= p.dd_flat then
        state.dd_state = "flat"
        state.pause_left = p.dd_pause
        force_flat = true
    elseif dd >= p.dd_half then
        state.dd_state = "half"
    elseif state.dd_state == "half" and dd < p.dd_half then
        state.dd_state = "full"
    end

    local pdc = percentile_map(raw_dc)
    local pds = percentile_map(raw_ds)
    local pr60 = percentile_map(raw_r60)
    local ranked, rank_of = {}, {}
    for _, id in ipairs(cand_ids) do
        local sc = 0.40 * (pdc[id] or 0) + 0.30 * (pds[id] or 0) + 0.30 * (pr60[id] or 0)
        table.insert(ranked, { id = id, s = sc })
    end
    table.sort(ranked, function(a, b)
        if a.s ~= b.s then return a.s > b.s end
        return a.id < b.id
    end)
    for idx, item in ipairs(ranked) do rank_of[item.id] = idx end

    local is_review = false
    if b_total >= 100 then
        if state.review_cd <= 0 then
            is_review = true
            state.review_cd = p.review_every - 1
        else
            state.review_cd -= 1
        end
    end

    local used = {}
    local sale_credit_paise = 0.0
    local held_count = 0
    for _ in next, held do held_count += 1 end

    local function emit_sell(id)
        if used[id] or held[id] == nil then return end
        if today[id] == nil then state.pending_sell[id] = true; return end
        used[id] = true
        state.pending_sell[id] = nil
        held_count -= 1
        sale_credit_paise += held[id] * today[id] * p.sale_credit
        table.insert(out, { id = id, units = 0 })
    end

    for _, id in ipairs(nivra.sorted_keys(held)) do
        local st = rings[id]
        local meta = state.pos[id]
        local c = today[id]
        local should_sell = force_flat or state.pending_sell[id] or jumped[id] or (b_total >= 100 and breadth < p.breadth_exit)
        if not should_sell and c ~= nil and st ~= nil and st.n >= 60 then
            local ma60 = st.sum60 / 60.0
            local atr20 = st.sum20tr / 20.0
            if c < ma60 - p.ma_buf_atr * atr20 then
                should_sell = true
            elseif is_review then
                local dc = dc_map[id]
                if dc ~= nil and dc > p.dc_exit then
                    should_sell = true
                elseif meta ~= nil and meta.age >= p.min_hold then
                    local rk = rank_of[id]
                    if rk == nil or rk > p.retain_rank then
                        should_sell = true
                    end
                end
            end
        end
        if should_sell then emit_sell(id) end
    end

    if not force_flat and state.dd_state ~= "flat" and b_total >= 100 and breadth >= p.breadth_min and (is_review or held_count < p.slots) then
        local scale = if state.dd_state == "half" then 0.5 else 1.0
        local spendable = cash + sale_credit_paise - eq * 0.05
        local max_enter = math.min(#ranked, p.enter_rank)
        for i = 1, max_enter do
            if held_count >= p.slots or spendable < 1200000 then break end
            local id = ranked[i].id
            if held[id] == nil and not used[id] and today[id] ~= nil then
                local natr = natr_map[id] or p.target_natr
                local vol_mult = math.min(1.2, p.target_natr / math.max(natr, 0.005))
                local w = math.min(p.max_weight, p.base_weight * vol_mult) * scale
                local budget = math.min(eq * w, spendable)
                local price = today[id] * 1.003
                local units = math.floor(budget / price)
                if units >= 1 and units * today[id] >= 1200000 then
                    used[id] = true
                    spendable -= units * price
                    held_count += 1
                    table.insert(out, { id = id, units = units })
                end
            end
        end
    end

    return out
end
