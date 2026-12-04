--[[ Volume-spike breakout (Gervais, Kaniel and Mingelgrin, JF 2001; Llorente et al., RFS 2002). Buy a liquid name when volume is at least volume_multiple times the prior volume_bars average, its close beats the prior channel_bars high and it closes in the top close_location of the range. Sell after hold_bars, or on a close below the signal bar low. ABI archive_bars_luau_v1.
]]

-- ---- shared daily-bar helpers (identical in every daily bar strategy) ----
-- Bars are parallel arrays. A signal on bar t fills at the next observed open,
-- so every rule below reads only bars <= t. History rows are {o, h, l, c, v}.

local function count(t)
    local n = 0
    for _ in next, t do
        n += 1
    end
    return n
end

-- Append today's bars. Restart a key's history on a bad print or an overnight
-- jump beyond `max_gap` (usually an unadjusted corporate action).
local function update_history(bars, state, params)
    local hist = state.hist
    if hist == nil then
        hist = {}
        state.hist = hist
    end
    local jumped = {}
    for i = 1, bars.len do
        local key = bars.id[i]
        local o, h, l, c, v = bars.open_paise[i], bars.high_paise[i], bars.low_paise[i], bars.close_paise[i], bars.volume[i]
        local rows = hist[key]
        if rows ~= nil and (o <= 0 or c <= 0 or math.abs(o / rows[#rows][4] - 1) > params.max_gap) then
            rows = nil
            table.insert(jumped, key)
        end
        if rows == nil then
            rows = {}
            hist[key] = rows
        end
        table.insert(rows, { o, h, l, c, v })
        if #rows > params.history_bars then
            table.remove(rows, 1)
        end
    end
    return hist, jumped
end

-- The strategy's estimate of the paper book for this split. The host resets
-- the book per split and never reports fills, so this tracks intended
-- holdings and estimated cash. Sale proceeds count as cash only from the next
-- bar, because same-timestamp fills compete for cash in id order.
local function new_book(split, bars, hist, params, state, execution)
    local b = state.book
    if b == nil or b.split ~= split or (execution and execution.reset) then
        b = {
            split = split, cash = params.capital_rupees * 100.0, incoming = 0.0,
            held = {}, entry = {}, age = {}, exits = {}, wanted = {}, bar = 0,
        }
        state.book = b
    else
        b.cash += b.incoming
        b.incoming = 0.0
    end
    if execution then
        b.cash = execution.cash_paise
        b.incoming = 0.0
        local held, entry, exits, age = {}, {}, {}, {}
        for _, key in ipairs(nivra.sorted_keys(execution.held)) do
            held[key] = rawget(execution.held, key)
        end
        for _, key in ipairs(nivra.sorted_keys(execution.entry_paise)) do
            entry[key] = rawget(execution.entry_paise, key)
        end
        for key in next, b.exits do
            if held[key] ~= nil then
                exits[key] = true
            end
        end
        for key, held_age in next, b.age do
            if held[key] ~= nil then
                age[key] = held_age
            end
        end
        b.held, b.entry, b.exits, b.age = held, entry, exits, age
    end
    b.bar += 1
    local index = {}
    for i = 1, bars.len do
        index[bars.id[i]] = i
    end
    for _, key in ipairs(nivra.sorted_keys(b.held)) do
        if index[key] ~= nil then
            b.age[key] = (b.age[key] or 0) + 1
        end
    end
    return { b = b, hist = hist, cost = params.cost_bps / 10000.0, index = index, used = {}, out = {} }
end

local function close_of(book, key)
    local rows = book.hist[key]
    return rows[#rows][4]
end

local function equity(book)
    local b = book.b
    local value = b.cash + b.incoming
    for _, key in ipairs(nivra.sorted_keys(b.held)) do
        local rows = book.hist[key]
        if rows ~= nil and #rows > 0 then
            value += b.held[key] * rows[#rows][4]
        end
    end
    return value
end

local function sell(book, key)
    local b = book.b
    if b.held[key] == nil then
        return
    end
    local row = book.index[key]
    if row == nil or book.used[row] then
        b.exits[key] = true
        return
    end
    local units = b.held[key]
    b.held[key] = nil
    b.entry[key] = nil
    b.age[key] = nil
    b.exits[key] = nil
    b.incoming += units * close_of(book, key) * (1 - book.cost)
    book.used[row] = true
    table.insert(book.out, { id = key, units = 0 })
end

-- Enter `rupees` of `key` at about today's close; false when it cannot.
local function buy(book, key, rupees)
    local b = book.b
    local row = book.index[key]
    if row == nil or book.used[row] or b.held[key] ~= nil or b.exits[key] then
        return false
    end
    local price = close_of(book, key) * (1 + book.cost)
    local units = math.floor(math.min(rupees * 100.0, b.cash) / price)
    if units < 1 then
        return false
    end
    b.cash -= units * price
    b.held[key] = units
    b.entry[key] = close_of(book, key)
    b.age[key] = 0
    book.used[row] = true
    table.insert(book.out, { id = key, units = units })
    return true
end

local function retry_exits(book)
    for _, key in ipairs(nivra.sorted_keys(book.b.exits)) do
        book.b.exits[key] = nil
        sell(book, key)
    end
end

local function top_up(book, slots)
    local b = book.b
    local per = equity(book) / 100.0 / slots
    for _, key in ipairs(b.wanted) do
        if count(b.held) >= slots then
            break
        end
        if b.held[key] == nil then
            buy(book, key, per)
        end
    end
end

-- Hold exactly `desired` (best first), equal weight over `slots`. Buys that
-- cash cannot cover yet are retried on later bars.
local function rebalance(book, desired, slots)
    local keep = {}
    for _, key in ipairs(desired) do
        keep[key] = true
    end
    for _, key in ipairs(nivra.sorted_keys(book.b.held)) do
        if not keep[key] then
            sell(book, key)
        end
    end
    book.b.wanted = table.clone(desired)
    top_up(book, slots)
end

local function adv_rupees(rows, n)
    local first = math.max(#rows - n + 1, 1)
    local total = 0.0
    for i = first, #rows do
        total += rows[i][4] * rows[i][5]
    end
    return total / (#rows - first + 1) / 100.0
end

local function liquid(rows, params, need)
    return #rows >= need and rows[#rows][4] >= params.min_price_rupees * 100
        and adv_rupees(rows, 20) >= params.min_adv_rupees
end

local function sma(closes, n)
    local total = 0.0
    for i = #closes - n + 1, #closes do
        total += closes[i]
    end
    return total / n
end

local function stdev_returns(closes, n)
    local first = math.max(#closes - n, 1)
    local rets = {}
    for i = first + 1, #closes do
        table.insert(rets, closes[i] / closes[i - 1] - 1)
    end
    local mean = 0.0
    for _, r in ipairs(rets) do
        mean += r
    end
    mean /= #rets
    local sq = 0.0
    for _, r in ipairs(rets) do
        sq += (r - mean) ^ 2
    end
    return (sq / math.max(#rets - 1, 1)) ^ 0.5
end
-- ---- end shared helpers ----

function on_bars(at_ms, split, bars, execution, params, state)
    local hist, jumped = update_history(bars, state, params)
    local book = new_book(split, bars, hist, params, state, execution)
    for _, key in ipairs(jumped) do
        sell(book, key)
    end
    retry_exits(book)
    local stops = state.stops
    if stops == nil then
        stops = {}
        state.stops = stops
    end
    local vol_n, channel_n = params.volume_bars, params.channel_bars
    local span = math.max(vol_n, channel_n)
    local picks = {}
    for i = 1, bars.len do
        local key = bars.id[i]
        local rows = hist[key]
        local last = rows[#rows]
        local h, l, c, v = last[2], last[3], last[4], last[5]
        if book.b.held[key] ~= nil then
            if (book.b.age[key] or 0) >= params.hold_bars or c < (stops[key] or 0) then
                sell(book, key)
            end
            continue
        end
        if not liquid(rows, params, span + 1) or h <= l then
            continue
        end
        local last_prior = #rows - 1
        local first_prior = math.max(#rows - span, 1)
        local total_volume = 0.0
        for j = math.max(last_prior - vol_n + 1, first_prior), last_prior do
            total_volume += rows[j][5]
        end
        local average = total_volume / vol_n
        local channel_high = -math.huge
        for j = math.max(last_prior - channel_n + 1, first_prior), last_prior do
            channel_high = math.max(channel_high, rows[j][2])
        end
        if average > 0 and v >= params.volume_multiple * average and c > channel_high
            and (c - l) / (h - l) >= 1 - params.close_location then
            table.insert(picks, { ratio = v / average, id = key, low = l })
        end
    end
    local per = equity(book) / 100.0 / params.slots
    table.sort(picks, function(a, b)
        if a.ratio ~= b.ratio then
            return a.ratio > b.ratio
        end
        return a.id > b.id
    end)
    for _, pick in ipairs(picks) do
        if count(book.b.held) >= params.slots then
            break
        end
        if buy(book, pick.id, per) then
            stops[pick.id] = pick.low
        end
    end
    return book.out
end
