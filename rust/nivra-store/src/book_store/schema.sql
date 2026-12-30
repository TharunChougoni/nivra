-- paper.sqlite v2. Append-only logs (fills, position_events, cash_ledger,
-- rollovers) and the materialized views a load reads (positions,
-- sleeve_cash, risk_latch, sleeve_authority). Money is INTEGER paise.

CREATE TABLE IF NOT EXISTS book (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    book_id TEXT NOT NULL CHECK (length(book_id) > 0),
    created_ms INTEGER NOT NULL,
    next_seq INTEGER NOT NULL CHECK (next_seq >= 1)
) STRICT;

CREATE TABLE IF NOT EXISTS sleeve_config (
    sleeve TEXT PRIMARY KEY CHECK (sleeve IN ('options', 'cash_intraday', 'cash_swing')),
    capital_paise INTEGER NOT NULL CHECK (capital_paise >= 0)
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS sessions (
    session TEXT PRIMARY KEY
        CHECK (session GLOB '[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]'),
    opened_ms INTEGER NOT NULL,
    closed_ms INTEGER
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS cost_stacks (
    sha256 TEXT PRIMARY KEY CHECK (length(sha256) = 64),
    body TEXT NOT NULL CHECK (json_valid(body))
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS fills (
    seq INTEGER PRIMARY KEY,
    order_id TEXT NOT NULL UNIQUE CHECK (length(order_id) > 0),
    session TEXT NOT NULL REFERENCES sessions (session),
    sleeve TEXT NOT NULL CHECK (sleeve IN ('options', 'cash_intraday', 'cash_swing')),
    product TEXT NOT NULL CHECK (product IN ('mis', 'cnc', 'nrml')),
    symbol TEXT NOT NULL CHECK (length(symbol) > 0),
    class TEXT NOT NULL CHECK (class IN ('equity', 'etf', 'option')),
    side TEXT NOT NULL CHECK (side IN ('buy', 'sell')),
    units INTEGER NOT NULL CHECK (units > 0),
    price_paise INTEGER NOT NULL CHECK (price_paise > 0),
    fee_paise INTEGER NOT NULL CHECK (fee_paise >= 0),
    cost_stack TEXT NOT NULL REFERENCES cost_stacks (sha256),
    availability TEXT NOT NULL CHECK (availability IN ('settled', 'buy_only')),
    settles_on TEXT,
    exit_reason TEXT CHECK (exit_reason IN (
        'stop', 'target', 'slot_end', 'mis_square_off', 'swing_exit',
        'strategy_exit', 'conversion_unwind', 'expiry_settle', 'operator')),
    at_ms INTEGER NOT NULL,
    CHECK ((sleeve = 'options') = (product = 'nrml')),
    CHECK (sleeve <> 'cash_intraday' OR product IN ('mis', 'cnc')),
    CHECK (sleeve <> 'cash_swing' OR product = 'cnc'),
    CHECK ((availability = 'buy_only') = (settles_on IS NOT NULL)),
    CHECK ((side = 'sell') = (exit_reason IS NOT NULL)),
    CHECK (side = 'sell' OR availability = 'settled')
) STRICT;

CREATE TABLE IF NOT EXISTS position_events (
    seq INTEGER PRIMARY KEY,
    event_id TEXT NOT NULL UNIQUE CHECK (length(event_id) > 0),
    session TEXT NOT NULL REFERENCES sessions (session),
    sleeve TEXT NOT NULL CHECK (sleeve IN ('options', 'cash_intraday', 'cash_swing')),
    kind TEXT NOT NULL CHECK (kind IN (
        'product_conversion', 'split', 'bonus', 'dividend', 'expiry_settle')),
    symbol TEXT NOT NULL CHECK (length(symbol) > 0),
    body TEXT NOT NULL CHECK (json_valid(body)),
    at_ms INTEGER NOT NULL,
    CHECK (kind <> 'expiry_settle' OR sleeve = 'options'),
    CHECK (kind <> 'product_conversion' OR sleeve = 'cash_intraday')
) STRICT;

CREATE TABLE IF NOT EXISTS cash_ledger (
    id INTEGER PRIMARY KEY,
    seq INTEGER NOT NULL CHECK (seq >= 0),
    sleeve TEXT NOT NULL CHECK (sleeve IN ('options', 'cash_intraday', 'cash_swing')),
    kind TEXT NOT NULL CHECK (kind IN (
        'capital', 'purchase', 'sale', 'fee', 'dividend', 'expiry_settle', 'settle')),
    availability TEXT NOT NULL CHECK (availability IN ('settled', 'buy_only')),
    settles_on TEXT,
    delta_paise INTEGER NOT NULL CHECK (delta_paise <> 0),
    at_ms INTEGER NOT NULL,
    CHECK ((availability = 'buy_only') = (settles_on IS NOT NULL))
) STRICT;
CREATE INDEX IF NOT EXISTS cash_ledger_seq ON cash_ledger (seq);

CREATE TABLE IF NOT EXISTS positions (
    sleeve TEXT NOT NULL CHECK (sleeve IN ('options', 'cash_intraday', 'cash_swing')),
    product TEXT NOT NULL CHECK (product IN ('mis', 'cnc', 'nrml')),
    symbol TEXT NOT NULL CHECK (length(symbol) > 0),
    units INTEGER NOT NULL CHECK (units > 0),
    cost_paise INTEGER NOT NULL CHECK (cost_paise >= 0),
    day_units INTEGER NOT NULL CHECK (day_units BETWEEN 0 AND units),
    opened_session TEXT NOT NULL,
    mark_paise INTEGER CHECK (mark_paise > 0),
    mark_ms INTEGER,
    PRIMARY KEY (sleeve, product, symbol),
    CHECK ((sleeve = 'options') = (product = 'nrml')),
    CHECK (sleeve <> 'cash_intraday' OR product IN ('mis', 'cnc')),
    CHECK (sleeve <> 'cash_swing' OR product = 'cnc'),
    CHECK ((mark_paise IS NULL) = (mark_ms IS NULL))
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS sleeve_cash (
    sleeve TEXT NOT NULL CHECK (sleeve IN ('options', 'cash_intraday', 'cash_swing')),
    availability TEXT NOT NULL CHECK (availability IN ('settled', 'buy_only')),
    settles_on TEXT,
    paise INTEGER NOT NULL CHECK (paise >= 0),
    CHECK ((availability = 'buy_only') = (settles_on IS NOT NULL)),
    CHECK (availability = 'settled' OR paise > 0)
) STRICT;
CREATE UNIQUE INDEX IF NOT EXISTS sleeve_cash_bucket
    ON sleeve_cash (sleeve, availability, ifnull(settles_on, ''));

CREATE TABLE IF NOT EXISTS risk_latch (
    scope TEXT NOT NULL CHECK (scope IN ('book', 'options', 'cash_intraday', 'cash_swing')),
    kind TEXT NOT NULL CHECK (kind IN ('daily_loss', 'drawdown', 'operator', 'stuck_position')),
    session TEXT NOT NULL DEFAULT '',
    latched_ms INTEGER NOT NULL,
    reason TEXT NOT NULL,
    PRIMARY KEY (scope, kind, session),
    CHECK (NOT (scope = 'cash_swing' AND kind = 'daily_loss')),
    CHECK ((kind = 'daily_loss') = (session <> ''))
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS sleeve_authority (
    sleeve TEXT PRIMARY KEY CHECK (sleeve = 'options'),
    state TEXT NOT NULL CHECK (state IN ('active', 'handoff', 'idle', 'stuck')),
    slot TEXT CHECK (slot IN ('open', 'midday', 'afternoon')),
    since_ms INTEGER,
    generation INTEGER NOT NULL CHECK (generation >= 0),
    updated_ms INTEGER NOT NULL,
    CHECK ((state IN ('active', 'handoff')) = (slot IS NOT NULL)),
    CHECK ((state IN ('handoff', 'stuck')) = (since_ms IS NOT NULL))
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS swing_orders (
    plan_id TEXT PRIMARY KEY CHECK (length(plan_id) > 0),
    symbol TEXT NOT NULL CHECK (length(symbol) > 0),
    units INTEGER NOT NULL CHECK (units > 0),
    entry_paise INTEGER NOT NULL,
    stop_paise INTEGER NOT NULL,
    target_paise INTEGER NOT NULL,
    valid_until TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('pending', 'entered', 'exited', 'cancelled', 'expired')),
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL,
    CHECK (0 < stop_paise AND stop_paise < entry_paise AND entry_paise < target_paise)
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS latency (
    stage TEXT NOT NULL CHECK (length(stage) > 0),
    bucket INTEGER NOT NULL CHECK (bucket BETWEEN 0 AND 64),
    count INTEGER NOT NULL CHECK (count >= 0),
    PRIMARY KEY (stage, bucket)
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS rollovers (
    from_session TEXT PRIMARY KEY REFERENCES sessions (session),
    to_session TEXT NOT NULL UNIQUE REFERENCES sessions (session),
    seq INTEGER NOT NULL UNIQUE,
    settled_paise INTEGER NOT NULL CHECK (settled_paise >= 0),
    events INTEGER NOT NULL CHECK (events >= 0),
    at_ms INTEGER NOT NULL,
    CHECK (to_session > from_session)
) STRICT, WITHOUT ROWID;
