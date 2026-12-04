--!nonstrict
-- RSI(2) mean reversion (Connors and Alvarez, "Short Term Trading Strategies
-- That Work", 2008; Wilder, 1978).
--
-- Buy a liquid name in an uptrend (close above its `trend_bars` average) when
-- its 2-bar Wilder RSI drops below `entry_rsi`. Sell when the close rises
-- above its `exit_bars` average, or after `max_hold_bars`. At most `slots`
-- names; the most oversold go first. ABI: archive_bars_luau_v1.

-- ---- shared daily-bar helpers (identical in every daily bar strategy) ----
-- Bars arrive as parallel 1-based columns in paise. A signal on bar t fills
-- at the next observed open, so every rule below reads only bars <= t.
-- History per id is five parallel arrays (o, h, l, c, v) with count n.

-- Append today's bars. Restart an id's history on a bad print or an overnight
-- jump beyond `max_gap` (NSE price bands stop ordinary moves near 20%, so a
-- bigger jump is usually an unadjusted corporate action).
local function history(bars, state, params)
    local hist = state.hist
    if hist == nil then
        hist = {}
        state.hist = hist
    end
    local jumped = {}
    local maxlen = params.history_bars
    local max_gap = params.max_gap
    local ids, opens, highs, lows = bars.id, bars.open_paise, bars.high_paise, bars.low_paise
    local closes, volumes = bars.close_paise, bars.volume
    for i = 1, bars.len do
        local id = ids[i]
        local o, c = opens[i], closes[i]
        local rows = hist[id]
        if rows ~= nil and (o <= 0 or c <= 0 or math.abs(o / rows.c[rows.n] - 1) > max_gap) then
            rows = nil
            table.insert(jumped, id)
        end
        if rows == nil then
            rows = { o = {}, h = {}, l = {}, c = {}, v = {}, n = 0 }
            hist[id] = rows
        end
        local n = rows.n + 1
        rows.o[n], rows.h[n], rows.l[n], rows.c[n], rows.v[n] = o, highs[i], lows[i], c, volumes[i]
        if n > maxlen then
            table.remove(rows.o, 1)
            table.remove(rows.h, 1)
            table.remove(rows.l, 1)
            table.remove(rows.c, 1)
            table.remove(rows.v, 1)
            n = maxlen
        end
        rows.n = n
    end
    return hist, jumped
end

local function count(t)
    local n = 0
    for _ in next, t do
        n += 1
    end
    return n
end

-- The strategy's estimate of the Rust paper book for this split. Rust resets
-- the book per split and never reports fills, so this tracks intended
-- holdings and estimated cash. Sale proceeds count as cash only from the next
-- bar, because same-timestamp fills compete for cash in id order and a buy
-- may settle before the sale that funds it.
local function new_book(split, bars, hist, execution, params, state)
    local book = state.book
    if book == nil or book.split ~= split then
        book = {
            split = split,
            cash = params.capital_rupees * 100.0,
            incoming = 0.0,
            held = {},
            entry = {},
            age = {},
            exits = {},
            wanted = {},
            bar = 0,
        }
        state.book = book
    else
        book.cash += book.incoming
        book.incoming = 0.0
    end
    if execution ~= false then
        book.cash = execution.cash_paise
        book.incoming = 0.0
        local held, entry, exits, age = {}, {}, {}, {}
        local from_held, from_entry = execution.held, execution.entry_paise
        for _, id in ipairs(nivra.sorted_keys(from_held)) do
            held[id] = from_held[id]
        end
        for _, id in ipairs(nivra.sorted_keys(from_entry)) do
            entry[id] = from_entry[id]
        end
        for id in next, book.exits do
            if held[id] ~= nil then
                exits[id] = true
            end
        end
        for id, held_bars in next, book.age do
            if held[id] ~= nil then
                age[id] = held_bars
            end
        end
        book.held, book.entry, book.exits, book.age = held, entry, exits, age
    end
    book.bar += 1
    local bk = {
        b = book,
        hist = hist,
        cost = params.cost_bps / 10000.0,
        index = {},
        used = {},
        out = {},
    }
    for i = 1, bars.len do
        bk.index[bars.id[i]] = i
    end
    for _, id in ipairs(nivra.sorted_keys(book.held)) do
        if bk.index[id] ~= nil then
            book.age[id] = (book.age[id] or 0) + 1
        end
    end
    return bk
end

local function close_of(bk, id)
    local rows = bk.hist[id]
    return rows.c[rows.n]
end

local function equity(bk)
    local b = bk.b
    local value = b.cash + b.incoming
    for _, id in ipairs(nivra.sorted_keys(b.held)) do
        local rows = bk.hist[id]
        if rows ~= nil then
            value += b.held[id] * rows.c[rows.n]
        end
    end
    return value
end

local function sell(bk, id)
    local b = bk.b
    local units = b.held[id]
    if units == nil then
        return
    end
    if bk.index[id] == nil or bk.used[id] then
        b.exits[id] = true
        return
    end
    b.held[id] = nil
    b.entry[id] = nil
    b.age[id] = nil
    b.exits[id] = nil
    b.incoming += units * close_of(bk, id) * (1 - bk.cost)
    bk.used[id] = true
    table.insert(bk.out, { id = id, units = 0 })
end

-- Enter `rupees` of `id` at about today's close; false when it cannot.
local function buy(bk, id, rupees)
    local b = bk.b
    if bk.index[id] == nil or bk.used[id] or b.held[id] ~= nil or b.exits[id] then
        return false
    end
    local price = close_of(bk, id) * (1 + bk.cost)
    local units = math.floor(math.min(rupees * 100.0, b.cash) / price)
    if units < 1 then
        return false
    end
    b.cash -= units * price
    b.held[id] = units
    b.entry[id] = close_of(bk, id)
    b.age[id] = 0
    bk.used[id] = true
    table.insert(bk.out, { id = id, units = units })
    return true
end

local function retry_exits(bk)
    local exits = bk.b.exits
    for _, id in ipairs(nivra.sorted_keys(exits)) do
        exits[id] = nil
        sell(bk, id)
    end
end

-- Buys that cash cannot cover yet are retried on later bars.
local function top_up(bk, slots)
    local b = bk.b
    local per = equity(bk) / 100.0 / slots
    for _, id in ipairs(b.wanted) do
        if count(b.held) >= slots then
            break
        end
        if b.held[id] == nil then
            buy(bk, id, per)
        end
    end
end

-- Hold exactly `desired` (best first), equal weight over `slots`.
local function rebalance(bk, desired, slots)
    local keep = {}
    for _, id in ipairs(desired) do
        keep[id] = true
    end
    for _, id in ipairs(nivra.sorted_keys(bk.b.held)) do
        if not keep[id] then
            sell(bk, id)
        end
    end
    bk.b.wanted = desired
    top_up(bk, slots)
end

local function adv_rupees(rows, n)
    local first = math.max(rows.n - n + 1, 1)
    local total = 0
    for i = first, rows.n do
        total += rows.c[i] * rows.v[i]
    end
    return total / (rows.n - first + 1) / 100.0
end

local function liquid(rows, params, need)
    return rows.n >= need
        and rows.c[rows.n] >= params.min_price_rupees * 100
        and adv_rupees(rows, 20) >= params.min_adv_rupees
end

-- Mean of the n values ending at index `last` of `xs`.
local function sma(xs, last, n)
    local total = 0
    for i = last - n + 1, last do
        total += xs[i]
    end
    return total / n
end

local function stdev_returns(closes, last, n)
    local first = last - n
    local rets = {}
    for i = first + 1, last do
        table.insert(rets, closes[i] / closes[i - 1] - 1)
    end
    local total = 0
    for _, r in ipairs(rets) do
        total += r
    end
    local mean = total / #rets
    local ss = 0
    for _, r in ipairs(rets) do
        ss += (r - mean) ^ 2
    end
    return (ss / math.max(#rets - 1, 1)) ^ 0.5
end

-- Sort {s = score, id = id} entries by score then id, both ascending or both
-- descending, so ties break the same way every run.
local function sort_scored(items, descending)
    table.sort(items, function(a, b)
        if a.s ~= b.s then
            if descending then
                return a.s > b.s
            end
            return a.s < b.s
        end
        if descending then
            return a.id > b.id
        end
        return a.id < b.id
    end)
end

local function ids_of(items, limit)
    local ids = {}
    for i = 1, math.min(#items, limit) do
        ids[i] = items[i].id
    end
    return ids
end
-- ---- end shared helpers ----

-- Wilder RSI from zero-seeded averages over the last `warmup` closes; 100 on a
-- flat window. (nivra.ring:wilder_rsi seeds differently and returns 50.)
local function rsi(closes, last, n, warmup)
    local first = math.max(last - warmup + 1, 1)
    local gain, loss = 0.0, 0.0
    for i = first + 1, last do
        local change = closes[i] - closes[i - 1]
        gain = (gain * (n - 1) + math.max(change, 0)) / n
        loss = (loss * (n - 1) + math.max(-change, 0)) / n
    end
    if loss == 0 then
        return 100.0
    end
    return 100.0 - 100.0 / (1.0 + gain / loss)
end

function on_bars(at_ms, split, bars, execution, params, state)
    local hist, jumped = history(bars, state, params)
    local bk = new_book(split, bars, hist, execution, params, state)
    for _, id in ipairs(jumped) do
        sell(bk, id)
    end
    retry_exits(bk)
    local trend = params.trend_bars
    local picks = {}
    for i = 1, bars.len do
        local id = bars.id[i]
        local rows = hist[id]
        if rows.n >= trend + 1 then
            local closes = rows.c
            local last = closes[rows.n]
            if bk.b.held[id] ~= nil then
                if last > sma(closes, rows.n, params.exit_bars) or bk.b.age[id] >= params.max_hold_bars then
                    sell(bk, id)
                end
            elseif last > sma(closes, rows.n, trend) and liquid(rows, params, trend + 1) then
                local value = rsi(closes, rows.n, 2, 30)
                if value < params.entry_rsi then
                    table.insert(picks, { s = value, id = id })
                end
            end
        end
    end
    sort_scored(picks, false)
    local per = equity(bk) / 100.0 / params.slots
    for _, pick in ipairs(picks) do
        if count(bk.b.held) >= params.slots then
            break
        end
        buy(bk, pick.id, per)
    end
    return bk.out
end
