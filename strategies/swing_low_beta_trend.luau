--!nonstrict
--[[ Correlation-aware minimum-variance low-beta trend (S7). Selects low-vol,
low-beta uptrending NSE stocks with greedy pairwise correlation penalty
(rejecting corr > 0.75) and very slow 20-session review cycle with a minimum
score-improvement hurdle to keep delivery turnover ultra-low. Warmup <= 81 bars.
ABI: archive_bars_luau_v1. ]]

local HIST = 85

local function finite(x)
    return type(x) == "number" and x == x and x ~= math.huge and x ~= -math.huge
end

local function pnum(p, k, def)
    local v = tonumber(rawget(p, k))
    if finite(v) then return v end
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

local function corr60(st1, st2)
    if st1 == nil or st2 == nil or st1.n < 60 or st2.n < 60 then return 0.0 end
    local s1, s2, s11, s22, s12, n = 0.0, 0.0, 0.0, 0.0, 0.0, 0
    for k = 0, 59 do
        if ring_at(st1.s, st1.idx, k) == ring_at(st2.s, st2.idx, k) then
            local a = ring_at(st1.r, st1.idx, k)
            local b = ring_at(st2.r, st2.idx, k)
            s1 += a; s2 += b; s11 += a * a; s22 += b * b; s12 += a * b
            n += 1
        end
    end
    if n < 30 then return 0.0 end
    local v1 = s11 / n - (s1 / n) ^ 2
    local v2 = s22 / n - (s2 / n) ^ 2
    if v1 <= 1e-10 or v2 <= 1e-10 then return 0.0 end
    return (s12 / n - (s1 / n) * (s2 / n)) / math.sqrt(v1 * v2)
end

function on_bars(at_ms, split, bars, execution, params, state)
    local out = {}
    if type(bars) ~= "table" or type(state) ~= "table" then return out end
    local p = {
        slots = pnum(params, "slots", 5),
        beta_target = pnum(params, "beta_target_bps", 6000) / 10000.0,
        corr_max = pnum(params, "corr_max_bps", 7500) / 10000.0,
        corr_pen = pnum(params, "corr_pen_bps", 3500) / 10000.0,
        breadth_min = pnum(params, "breadth_min_bps", 3000) / 10000.0,
        breadth_exit = pnum(params, "breadth_exit_bps", 2000) / 10000.0,
        retain_rank = pnum(params, "retain_rank", 40),
        review_every = pnum(params, "review_every", 20),
        swap_hurdle = pnum(params, "swap_hurdle_bps", 800) / 10000.0,
        ma_buf_atr = pnum(params, "ma_buf_atr_bps", 150) / 100.0,
        max_weight = pnum(params, "max_weight_bps", 2300) / 10000.0,
        base_weight = pnum(params, "base_weight_bps", 1900) / 10000.0,
        target_natr = pnum(params, "target_natr_bps", 200) / 10000.0,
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
    local today, jumped = {}, {}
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
        if st == nil then st = ring_new(); rings[id] = st end
        local had_prev = (st.n >= 1 and st.s[st.idx] == sess - 1)
        local ret = ring_push(st, h, l, c, v, sess)
        if had_prev and c >= p.min_price and (c * v) / 100.0 >= p.min_adv * 0.5 then
            table.insert(mkt_rets, ret)
        end
    end

    local m_t = 0.0
    if #mkt_rets >= 30 then
        table.sort(mkt_rets)
        m_t = mkt_rets[math.floor((#mkt_rets + 1) / 2)]
    end
    state.mkt[sess] = m_t
    if sess > HIST + 5 then state.mkt[sess - HIST - 5] = nil end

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
    end
    for id in next, state.pending_sell do if held[id] == nil then state.pending_sell[id] = nil end end

    if eq > state.peak_eq then state.peak_eq = eq end
    local dd = if state.peak_eq > 0 then (1.0 - eq / state.peak_eq) else 0.0

    local b_total, b_above = 0, 0
    local cand_ids = {}
    local raw_nv, raw_nb, raw_r60, raw_nds = {}, {}, {}, {}
    local natr_map = {}
    local mkt = state.mkt

    for i = 1, bars.len do
        local id = ids[i]
        local st = rings[id]
        if st ~= nil and st.n >= 40 then
            local c = st.c[st.idx]
            local adv = st.sum20tv / 20.0
            if c >= p.min_price and adv >= p.min_adv then
                b_total += 1
                if c > st.sum40 / 40.0 then b_above += 1 end
                if st.n >= 62 then
                    local ma60 = st.sum60 / 60.0
                    local c60 = ring_at(st.c, st.idx, 60)
                    local r60 = if c60 > 0 then math.log(c / c60) else -1.0
                    if c > ma60 and r60 > 0 then
                        local sm, sr, smm, smr, srr, ds2, cnt = 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0
                        for k = 0, 59 do
                            local rk = ring_at(st.r, st.idx, k)
                            if rk < 0 then ds2 += rk * rk end
                            local mk = mkt[ring_at(st.s, st.idx, k)]
                            if mk ~= nil then
                                sm += mk; sr += rk; smm += mk * mk; smr += mk * rk; srr += rk * rk
                                cnt += 1
                            end
                        end
                        if cnt >= 45 then
                            local vm = smm / cnt - (sm / cnt) ^ 2
                            local vr = math.max(0.0, srr / cnt - (sr / cnt) ^ 2)
                            local cov = smr / cnt - (sm / cnt) * (sr / cnt)
                            local beta = if vm > 1e-10 then (cov / vm) else 1.0
                            if beta >= 0.15 and beta <= 1.10 then
                                local sd60 = math.sqrt(vr)
                                local ds = math.sqrt(ds2 / 60.0)
                                natr_map[id] = (st.sum20tr / 20.0) / c
                                table.insert(cand_ids, id)
                                table.insert(raw_nv, { id = id, v = -sd60 })
                                table.insert(raw_nb, { id = id, v = -math.abs(beta - p.beta_target) })
                                table.insert(raw_r60, { id = id, v = r60 })
                                table.insert(raw_nds, { id = id, v = -ds })
                            end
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

    local pnv = percentile_map(raw_nv)
    local pnb = percentile_map(raw_nb)
    local pr60 = percentile_map(raw_r60)
    local pnds = percentile_map(raw_nds)
    local score_of, rank_of, ranked = {}, {}, {}
    for _, id in ipairs(cand_ids) do
        local sc = 0.35 * (pnv[id] or 0) + 0.25 * (pnb[id] or 0) + 0.25 * (pr60[id] or 0) + 0.15 * (pnds[id] or 0)
        score_of[id] = sc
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
    local active_held = {}
    local held_count = 0
    for id in next, held do
        active_held[id] = true
        held_count += 1
    end

    local function emit_sell(id)
        if used[id] or held[id] == nil then return end
        if today[id] == nil then state.pending_sell[id] = true; return end
        used[id] = true
        state.pending_sell[id] = nil
        active_held[id] = nil
        held_count -= 1
        sale_credit_paise += held[id] * today[id] * p.sale_credit
        table.insert(out, { id = id, units = 0 })
    end

    local swapped = false
    for _, id in ipairs(nivra.sorted_keys(held)) do
        local st = rings[id]
        local c = today[id]
        local should_sell = force_flat or state.pending_sell[id] or jumped[id] or (b_total >= 100 and breadth < p.breadth_exit)
        if not should_sell and c ~= nil and st ~= nil and st.n >= 60 then
            local ma60 = st.sum60 / 60.0
            local atr20 = st.sum20tr / 20.0
            if c < ma60 - p.ma_buf_atr * atr20 then
                should_sell = true
            elseif is_review and not swapped then
                local rk = rank_of[id]
                if rk == nil or rk > p.retain_rank then
                    local cur_sc = score_of[id] or 0.0
                    local top_sc = if #ranked > 0 then ranked[1].s else 0.0
                    if top_sc - cur_sc >= p.swap_hurdle then
                        should_sell = true
                        swapped = true
                    end
                end
            end
        end
        if should_sell then emit_sell(id) end
    end

    if not force_flat and state.dd_state ~= "flat" and b_total >= 100 and breadth >= p.breadth_min and (is_review or held_count < p.slots) then
        local scale = if state.dd_state == "half" then 0.5 else 1.0
        local spendable = cash + sale_credit_paise - eq * 0.05
        local pool_n = math.min(#ranked, 30)
        while held_count < p.slots and spendable >= 1200000 do
            local best_id, best_j = nil, -1e9
            for i = 1, pool_n do
                local cand = ranked[i]
                local id = cand.id
                if not active_held[id] and not used[id] and today[id] ~= nil then
                    local max_c = -1.0
                    for hid in next, active_held do
                        local cr = corr60(rings[id], rings[hid])
                        if cr > max_c then max_c = cr end
                    end
                    if max_c <= p.corr_max then
                        local j = cand.s - p.corr_pen * math.max(0.0, max_c)
                        if j > best_j then
                            best_j = j
                            best_id = id
                        end
                    end
                end
            end
            if best_id == nil then break end
            local natr = natr_map[best_id] or p.target_natr
            local vol_mult = math.min(1.2, p.target_natr / math.max(natr, 0.005))
            local w = math.min(p.max_weight, p.base_weight * vol_mult) * scale
            local budget = math.min(eq * w, spendable)
            local price = today[best_id] * 1.003
            local units = math.floor(budget / price)
            if units >= 1 and units * today[best_id] >= 1200000 then
                used[best_id] = true
                active_held[best_id] = true
                spendable -= units * price
                held_count += 1
                table.insert(out, { id = best_id, units = units })
            else
                used[best_id] = true
            end
        end
    end

    return out
end
