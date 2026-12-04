--[[ Opening-range breakout on minute bars (Crabel 1990; Zarattini, Barbon and Aziz 2024). Until last_entry_minute, buy a name the first time a bar closes above the opening range high by buffer_bps, if its opening-range volume is at least min_rel_volume times its average over volume_days sessions. Sell on a close below the range low, or from flat_minute. ABI archive_bars_luau_v1.
]]

-- ---- shared minute-bar helpers (identical in every minute bar strategy) ----
-- Bars are parallel arrays, one per minute. A signal on the bar starting at
-- minute m fills at the next observed open, so rules read only bars that have
-- closed. Minutes count from IST midnight: 555 is 09:15, the first NSE cash
-- bar, and 929 is 15:29, the last.

local function count(t)
    local n = 0
    for _ in next, t do
        n += 1
    end
    return n
end

-- Per-key session state: today's open, high, low, volume and minute count,
-- plus the previous session's last close.
local function update_sessions(day, bars, state)
    local sessions = state.sessions
    if sessions == nil then
        sessions = {}
        state.sessions = sessions
    end
    for i = 1, bars.len do
        local key = bars.id[i]
        local h, l, c, v = bars.high_paise[i], bars.low_paise[i], bars.close_paise[i], bars.volume[i]
        local s = sessions[key]
        if s == nil or s.day ~= day then
            local prev = nil
            if s ~= nil then
                prev = s.close
            end
            s = {
                day = day, prev_close = prev, open = bars.open_paise[i], high = h, low = l,
                volume = 0, bars = 0, done = false,
            }
            sessions[key] = s
        end
        s.high = math.max(s.high, h)
        s.low = math.min(s.low, l)
        s.close = c
        s.volume += v
        s.bars += 1
    end
    return sessions
end

-- The strategy's estimate of the paper book for this split. The host resets
-- the book per split and never reports fills, so this tracks intended
-- holdings and estimated cash. Sale proceeds count as cash from the next bar,
-- because same-timestamp fills compete for cash in id order.
local function new_book(split, bars, params, state, execution)
    local b = state.book
    if b == nil or b.split ~= split or (execution and execution.reset) then
        b = {
            split = split, cash = params.capital_rupees * 100.0, incoming = 0.0,
            held = {}, entry = {}, exits = {},
        }
        state.book = b
    else
        b.cash += b.incoming
        b.incoming = 0.0
    end
    if execution then
        b.cash = execution.cash_paise
        b.incoming = 0.0
        local held, entry, exits = {}, {}, {}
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
        b.held, b.entry, b.exits = held, entry, exits
    end
    local index = {}
    for i = 1, bars.len do
        index[bars.id[i]] = i
    end
    return { b = b, bars = bars, cost = params.cost_bps / 10000.0, index = index, used = {}, out = {} }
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
    b.exits[key] = nil
    b.incoming += units * book.bars.close_paise[row] * (1 - book.cost)
    book.used[row] = true
    table.insert(book.out, { id = key, units = 0 })
end

local function buy(book, key, rupees)
    local b = book.b
    local row = book.index[key]
    if row == nil or book.used[row] or b.held[key] ~= nil or b.exits[key] then
        return false
    end
    local close = book.bars.close_paise[row]
    local price = close * (1 + book.cost)
    local units = math.floor(math.min(rupees * 100.0, b.cash) / price)
    if units < 1 then
        return false
    end
    b.cash -= units * price
    b.held[key] = units
    b.entry[key] = close
    book.used[row] = true
    table.insert(book.out, { id = key, units = units })
    return true
end

local function per_slot(book, slots)
    local b = book.b
    return (b.cash + b.incoming) / 100.0 / math.max(slots - count(b.held), 1)
end

-- Retry deferred exits; flatten everything from `flat_minute`.
local function housekeeping(book, minute, params)
    for _, key in ipairs(nivra.sorted_keys(book.b.exits)) do
        book.b.exits[key] = nil
        sell(book, key)
    end
    if minute >= params.flat_minute then
        for _, key in ipairs(nivra.sorted_keys(book.b.held)) do
            sell(book, key)
        end
        return true
    end
    return false
end
-- ---- end shared helpers ----

function on_bars(at_ms, split, bars, execution, params, state)
    local day, minute = nivra.ist_day(at_ms), nivra.ist_minute(at_ms)
    local sessions = update_sessions(day, bars, state)
    local book = new_book(split, bars, params, state, execution)
    if housekeeping(book, minute, params) then
        return book.out
    end
    local history = state.range_volume
    if history == nil then
        history = {}
        state.range_volume = history
    end
    local range_end = 555 + params.range_minutes
    for i = 1, bars.len do
        local key = bars.id[i]
        local c = bars.close_paise[i]
        local s = sessions[key]
        if minute < range_end then
            continue
        end
        if s.range_high == nil then
            s.range_high, s.range_low, s.range_volume = s.high, s.low, s.volume
            local past = history[key]
            if past == nil then
                past = {}
                history[key] = past
            end
            s.rel_volume = nil
            if #past > 0 then
                local total = 0.0
                for _, v in ipairs(past) do
                    total += v
                end
                s.rel_volume = s.range_volume / (total / #past)
            end
            table.insert(past, s.range_volume)
            while #past > params.volume_days do
                table.remove(past, 1)
            end
        end
        if book.b.held[key] ~= nil then
            if c < s.range_low then
                sell(book, key)
            end
            continue
        end
        if s.done or minute > params.last_entry_minute or s.rel_volume == nil
            or s.rel_volume < params.min_rel_volume then
            continue
        end
        if c > s.range_high * (1 + params.buffer_bps / 10000.0) then
            s.done = true
            if count(book.b.held) < params.slots then
                buy(book, key, per_slot(book, params.slots))
            end
        end
    end
    return book.out
end
