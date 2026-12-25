--!nonstrict
--[[ Volatility-managed 5-factor ML ensemble with pairwise decorrelation (cash_swing, ABI v2).
Combines the top 5 orthogonal 10-year NSE Explore ICIR factors:
  1. low_volatility (+4.27 ICIR)
  2. volume_range_compression (+2.82 ICIR)
  3. pullback_uptrend (+2.74 ICIR)
  4. high_52w_proximity (+2.27 ICIR)
  5. residual_momentum (+1.77 ICIR)
Scaled causally by Moreira-Muir volatility management (`bars.market.market_vol_20d_bps`,
-4.67 ICIR / 92.3% hit) and market breadth (`bars.market.breadth_above_50ma_bps`), with
greedy 60-day pairwise correlation filtering (corr <= 0.72) across the 5 slots.
Parsimonious: 11 parameters. Warmup <= 105 bars. ABI: archive_bars_luau_v1. ]]

local HIST = 105

local function finite(x)
    return type(x) == "number" and x == x and x ~= math.huge and x ~= -math.huge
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

local function ring_new()
    return {
        c = table.create(HIST, 0),
        r = table.create(HIST, 0),
        tr = table.create(HIST, 0),
        tv = table.create(HIST, 0),
        s = table.create(HIST, 0),
        n = 0,
        idx = 0,
        sum50 = 0.0,
        sum100 = 0.0,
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
    if st.n >= 50 then st.sum50 -= ring_at(st.c, st.idx, 49) end
    if st.n >= 100 then st.sum100 -= ring_at(st.c, st.idx, 99) end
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
    st.sum50 += c
    st.sum100 += c
    st.sum20tr += tr
    st.sum20tv += tv
end

local function corr60(st1, st2)
    if st1 == nil or st2 == nil or st1.n < 60 or st2.n < 60 then return 0.0 end
    local s1, s2, s11, s22, s12, n = 0.0, 0.0, 0.0, 0.0, 0.0, 0
    for k = 0, 59 do
        if ring_at(st1.s, st1.idx, k) == ring_at(st2.s, st2.idx, k) then
            local x = ring_at(st1.r, st1.idx, k)
            local y = ring_at(st2.r, st2.idx, k)
            s1 += x; s2 += y; s11 += x * x; s22 += y * y; s12 += x * y; n += 1
        end
    end
    if n < 30 then return 0.0 end
    local num = n * s12 - s1 * s2
    local d1 = n * s11 - s1 * s1
    local d2 = n * s22 - s2 * s2
    if d1 <= 1e-12 or d2 <= 1e-12 then return 0.0 end
    return num / math.sqrt(d1 * d2)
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
        rebalance_bars = pnum(params, "rebalance_bars", 20),
        target_mkt_vol_bps = pnum(params, "target_mkt_vol_bps", 2200),
        breadth_min_bps = pnum(params, "breadth_min_bps", 3800),
        breadth_exit_bps = pnum(params, "breadth_exit_bps", 2400),
        retain_rank = pnum(params, "retain_rank", 30),
        trail_atr = pnum(params, "trail_atr_bps", 360) / 100.0,
        max_weight = pnum(params, "max_weight_bps", 2200) / 10000.0,
        min_price = pnum(params, "min_price_rupees", 100) * 100,
        min_adv = pnum(params, "min_adv_rupees", 100000000),
        sale_credit = pnum(params, "sale_credit_bps", 7800) / 10000.0,
    }

    if execution ~= false and execution.reset then
        if state.last_at ~= nil and at_ms < state.last_at then state.rings = nil end
        state.pos = {}
        state.review_cd = 0
        state.pending_sell = {}
    end
    state.last_at = at_ms
    if state.rings == nil then
        state.rings = {}
        state.pos = {}
        state.review_cd = 0
        state.pending_sell = {}
        state.sess = 0
    end
    state.sess = (state.sess or 0) + 1
    local sess = state.sess

    local rings = state.rings
    local today, jumped = {}, {}
    local ids, opens, highs, lows, closes, vols =
        bars.id, bars.open_paise, bars.high_paise, bars.low_paise, bars.close_paise, bars.volume

    for i = 1, bars.len do
        local id = ids[i]
        local o, h, l, c, v = opens[i], highs[i], lows[i], closes[i], vols[i]
        today[id] = c
        local st = rings[id]
        if st ~= nil and st.n > 0 then
            local prev_c = st.c[st.idx]
            if o <= 0 or c <= 0 or prev_c <= 0 or math.abs(o / prev_c - 1.0) > 0.25 then
                st = nil
                jumped[id] = true
            end
        end
        if st == nil then st = ring_new(); rings[id] = st end
        ring_push(st, h, l, c, v, sess)
    end

    local held = {}
    local cash = 0.0
    if execution ~= false then
        cash = execution.cash_paise
        for _, id in ipairs(nivra.sorted_keys(execution.held)) do held[id] = execution.held[id] end
    end

    local eq = cash
    for id, units in next, held do
        local st = rings[id]
        local c = today[id] or (st and st.n > 0 and st.c[st.idx]) or 0
        eq += units * c
        local meta = state.pos[id]
        if meta == nil then meta = { age = 0, peak_c = c }; state.pos[id] = meta end
        if today[id] ~= nil then
            meta.age += 1
            if c > meta.peak_c then meta.peak_c = c end
        end
    end
    for id in next, state.pos do if held[id] == nil then state.pos[id] = nil end end
    for id in next, state.pending_sell do if held[id] == nil then state.pending_sell[id] = nil end end

    -- Read causal ABI v2 market regime (vol-managed exposure + breadth)
    local mkt = bars.market
    local mkt_vol_bps = 1600.0
    local breadth50_bps = nil
    if type(mkt) == "table" then
        if finite(mkt.market_vol_20d_bps) and mkt.market_vol_20d_bps > 0 then
            mkt_vol_bps = mkt.market_vol_20d_bps
        end
        if finite(mkt.breadth_above_50ma_bps) and mkt.total >= 50 then
            breadth50_bps = mkt.breadth_above_50ma_bps
        end
    end

    local b_total, b_above = 0, 0
    local cand_ids = {}
    local f_lowvol, f_vrc, f_pullback, f_highprox, f_mom = {}, {}, {}, {}, {}
    local natr_map = {}

    for i = 1, bars.len do
        local id = ids[i]
        local st = rings[id]
        if st ~= nil and st.n >= 50 then
            local c = st.c[st.idx]
            local adv = st.sum20tv / 20.0
            if c >= p.min_price and adv >= p.min_adv then
                b_total += 1
                local ma50 = st.sum50 / 50.0
                if c > ma50 then b_above += 1 end
                if st.n >= 101 then
                    local ma100 = st.sum100 / 100.0
                    local natr = (st.sum20tr / 20.0) / c
                    natr_map[id] = natr
                    if c > ma50 and ma50 > ma100 and natr <= 0.036 then
                        local c5 = ring_at(st.c, st.idx, 5)
                        local c90 = ring_at(st.c, st.idx, 90)
                        if c5 > 0 and c90 > 0 then
                            local rsum, rsq = 0.0, 0.0
                            for k = 0, 19 do
                                local rk = ring_at(st.r, st.idx, k)
                                rsum += rk
                                rsq += rk * rk
                            end
                            local mean20 = rsum / 20.0
                            local sd20 = math.sqrt(math.max(1e-10, rsq / 20.0 - mean20 * mean20))
                            local hi100 = c
                            for k = 0, 99 do
                                local ck = ring_at(st.c, st.idx, k)
                                if ck > hi100 then hi100 = ck end
                            end
                            local mom90 = (c5 / c90 - 1.0) / (sd20 + 0.004)
                            if mom90 > 0.0 then
                                local ret5 = c / c5 - 1.0
                                local hi_prox = if hi100 > 0 then (c / hi100) else 0.0
                                table.insert(cand_ids, id)
                                table.insert(f_lowvol, { id = id, v = -sd20 })
                                table.insert(f_vrc, { id = id, v = -natr })
                                table.insert(f_pullback, { id = id, v = -ret5 })
                                table.insert(f_highprox, { id = id, v = hi_prox })
                                table.insert(f_mom, { id = id, v = mom90 })
                            end
                        end
                    end
                end
            end
        end
    end

    if breadth50_bps == nil and b_total >= 50 then
        breadth50_bps = (b_above / b_total) * 10000.0
    end
    local breadth_val = breadth50_bps or 0.0

    local vol_scale = clamp(p.target_mkt_vol_bps / math.max(mkt_vol_bps, p.target_mkt_vol_bps), 0.35, 1.0)
    local breadth_scale = 0.0
    if breadth_val >= p.breadth_min_bps then
        breadth_scale = 1.0
    elseif breadth_val > p.breadth_exit_bps then
        breadth_scale = (breadth_val - p.breadth_exit_bps) / math.max(1.0, p.breadth_min_bps - p.breadth_exit_bps)
    end
    local gross_scale = vol_scale * breadth_scale
    local force_flat = b_total >= 50 and breadth_val < p.breadth_exit_bps

    local p_lv = percentile_map(f_lowvol)
    local p_vrc = percentile_map(f_vrc)
    local p_pb = percentile_map(f_pullback)
    local p_hp = percentile_map(f_highprox)
    local p_mom = percentile_map(f_mom)

    local ranked, rank_of = {}, {}
    for _, id in ipairs(cand_ids) do
        local sc = 0.30 * (p_lv[id] or 0)
            + 0.20 * (p_vrc[id] or 0)
            + 0.12 * (p_pb[id] or 0)
            + 0.16 * (p_hp[id] or 0)
            + 0.22 * (p_mom[id] or 0)
        table.insert(ranked, { id = id, s = sc })
    end
    table.sort(ranked, function(a, b)
        if a.s ~= b.s then return a.s > b.s end
        return a.id < b.id
    end)
    for idx, item in ipairs(ranked) do rank_of[item.id] = idx end

    local is_review = false
    if b_total >= 50 then
        if state.review_cd <= 0 then
            is_review = true
            state.review_cd = p.rebalance_bars - 1
        else
            state.review_cd -= 1
        end
    end

    local used = {}
    local sale_credit_paise = 0.0
    local held_count = 0
    local active_ids = {}
    for id in next, held do held_count += 1; active_ids[id] = true end

    local function emit_sell(id)
        if used[id] or held[id] == nil then return end
        if today[id] == nil then state.pending_sell[id] = true; return end
        used[id] = true
        state.pending_sell[id] = nil
        active_ids[id] = nil
        held_count -= 1
        sale_credit_paise += held[id] * today[id] * p.sale_credit
        table.insert(out, { id = id, units = 0 })
    end

    for _, id in ipairs(nivra.sorted_keys(held)) do
        local st = rings[id]
        local meta = state.pos[id]
        local c = today[id]
        local should_sell = force_flat or state.pending_sell[id] or jumped[id]
        if not should_sell and c ~= nil and st ~= nil and st.n >= 50 then
            local ma50 = st.sum50 / 50.0
            local atr20 = st.sum20tr / 20.0
            if c < ma50 - 1.3 * atr20 then
                should_sell = true
            elseif meta ~= nil and c < meta.peak_c - p.trail_atr * atr20 then
                should_sell = true
            elseif is_review and meta ~= nil and meta.age >= p.rebalance_bars then
                local rk = rank_of[id]
                if rk == nil or rk > p.retain_rank then should_sell = true end
            end
        end
        if should_sell then emit_sell(id) end
    end

    local min_pos_paise = math.max(100000, eq * 0.04)
    if not force_flat and gross_scale >= 0.30 and b_total >= 50 and (is_review or held_count < p.slots) then
        local spendable = cash + sale_credit_paise - eq * 0.03
        local max_enter = math.min(#ranked, p.slots * 6)
        for i = 1, max_enter do
            if held_count >= p.slots or spendable < min_pos_paise then break end
            local id = ranked[i].id
            if held[id] == nil and not used[id] and today[id] ~= nil then
                local st_cand = rings[id]
                local correlated = false
                for hid in next, active_ids do
                    if corr60(st_cand, rings[hid]) > 0.72 then
                        correlated = true
                        break
                    end
                end
                if not correlated then
                    local natr = natr_map[id] or 0.02
                    local inv_vol = clamp(0.020 / math.max(natr, 0.008), 0.70, 1.20)
                    local w = math.min(p.max_weight, (gross_scale / p.slots) * inv_vol)
                    local budget = math.min(eq * w, spendable)
                    local price = today[id] * 1.003
                    local units = math.floor(budget / price)
                    if units >= 1 and units * today[id] >= min_pos_paise then
                        used[id] = true
                        active_ids[id] = true
                        spendable -= units * price
                        held_count += 1
                        table.insert(out, { id = id, units = units })
                    end
                end
            end
        end
    end

    return out
end
