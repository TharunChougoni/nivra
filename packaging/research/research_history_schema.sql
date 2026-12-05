-- Outside market data for research. Live trading never reads this schema.
-- Every row belongs to one release. A release is loaded whole, checked, made
-- active, and deleted whole. Prices are whole paise and never adjusted.
-- Apply once to the archive database with `psql ARCHIVE_URL -f` this file,
-- then load releases with `load_release.py`. Safe to apply again.
CREATE SCHEMA IF NOT EXISTS research_history;
SET search_path = research_history, public;

CREATE TABLE IF NOT EXISTS releases (
    release_id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    name text NOT NULL CHECK (name <> ''),
    manifest_sha256 text NOT NULL UNIQUE CHECK (manifest_sha256 ~ '^[0-9a-f]{64}$'),
    manifest jsonb NOT NULL,
    loaded_at timestamptz NOT NULL DEFAULT now(),
    complete boolean NOT NULL DEFAULT false
);
-- The release readers use when they name a dataset and pin no checksum.
CREATE TABLE IF NOT EXISTS active_releases (
    name text PRIMARY KEY,
    release_id integer NOT NULL REFERENCES releases
);

-- Daily cash bars -----------------------------------------------------------
CREATE TABLE IF NOT EXISTS instruments (
    release_id integer NOT NULL REFERENCES releases ON DELETE CASCADE,
    instrument_id integer NOT NULL,
    -- NSE_EQ|ISIN of the company's newest ISIN. An earlier stretch of prices
    -- that cannot be joined to the next (a demerger) is `NSE_EQ|ISIN#n`.
    key text NOT NULL,
    symbol text NOT NULL,
    isins text NOT NULL,
    first_day date NOT NULL,
    last_day date NOT NULL,
    PRIMARY KEY (release_id, instrument_id),
    UNIQUE (release_id, key)
);
CREATE TABLE IF NOT EXISTS daily_bars (
    release_id integer NOT NULL,
    instrument_id integer NOT NULL,
    day date NOT NULL,
    o bigint NOT NULL, h bigint NOT NULL, l bigint NOT NULL, c bigint NOT NULL,
    volume bigint NOT NULL,
    CHECK (l > 0 AND l <= least(o, c) AND h >= greatest(o, c) AND volume >= 0)
);
CREATE TABLE IF NOT EXISTS corporate_actions (
    release_id integer NOT NULL REFERENCES releases ON DELETE CASCADE,
    instrument_id integer NOT NULL,
    ex_date date NOT NULL,
    kind text NOT NULL CHECK (kind IN ('split', 'bonus')),
    shares_before integer NOT NULL CHECK (shares_before > 0),
    shares_after integer NOT NULL CHECK (shares_after > 0 AND shares_after <> shares_before),
    source text NOT NULL,
    PRIMARY KEY (release_id, instrument_id, ex_date, kind)
);

-- Option minute bars --------------------------------------------------------
CREATE TABLE IF NOT EXISTS option_contracts (
    release_id integer NOT NULL REFERENCES releases ON DELETE CASCADE,
    contract_id integer NOT NULL,
    underlying text NOT NULL,
    expiry date NOT NULL,
    strike_paise integer NOT NULL,
    option_type text NOT NULL CHECK (option_type IN ('CE', 'PE')),
    PRIMARY KEY (release_id, contract_id),
    UNIQUE (release_id, underlying, expiry, strike_paise, option_type)
);
CREATE TABLE IF NOT EXISTS option_minute_bars (
    release_id integer NOT NULL,
    contract_id integer NOT NULL,
    -- Start of the minute, Unix milliseconds.
    bar_ms bigint NOT NULL,
    o integer NOT NULL, h integer NOT NULL, l integer NOT NULL, c integer NOT NULL,
    volume bigint NOT NULL,
    -- Null when the source did not carry it. Never zero for unknown.
    oi bigint,
    CHECK (bar_ms % 60000 = 0 AND l > 0 AND l <= least(o, c) AND h >= greatest(o, c) AND volume >= 0)
);
CREATE TABLE IF NOT EXISTS index_minute_bars (
    release_id integer NOT NULL,
    underlying text NOT NULL,
    bar_ms bigint NOT NULL,
    o integer NOT NULL, h integer NOT NULL, l integer NOT NULL, c integer NOT NULL,
    CHECK (bar_ms % 60000 = 0 AND l > 0 AND l <= least(o, c) AND h >= greatest(o, c))
);
-- The official lot size of an expiry on a session. It can change while the
-- contract trades.
CREATE TABLE IF NOT EXISTS option_lots (
    release_id integer NOT NULL REFERENCES releases ON DELETE CASCADE,
    underlying text NOT NULL,
    session date NOT NULL,
    expiry date NOT NULL,
    lot_size integer NOT NULL CHECK (lot_size > 0),
    PRIMARY KEY (release_id, underlying, session, expiry)
);
-- How a session compares with the official daily file. Readers use only
-- sessions marked usable.
CREATE TABLE IF NOT EXISTS option_sessions (
    release_id integer NOT NULL REFERENCES releases ON DELETE CASCADE,
    underlying text NOT NULL,
    session date NOT NULL,
    expiry date NOT NULL,
    usable boolean NOT NULL,
    detail json NOT NULL,
    PRIMARY KEY (release_id, underlying, session, expiry)
);

SELECT create_hypertable('daily_bars', by_range('day', INTERVAL '1 year'), create_default_indexes => false, if_not_exists => true);
SELECT create_hypertable('option_minute_bars', by_range('bar_ms', 2592000000::bigint), create_default_indexes => false, if_not_exists => true);
SELECT create_hypertable('index_minute_bars', by_range('bar_ms', 31536000000::bigint), create_default_indexes => false, if_not_exists => true);
ALTER TABLE daily_bars SET (timescaledb.compress, timescaledb.compress_segmentby = 'release_id', timescaledb.compress_orderby = 'day, instrument_id');
ALTER TABLE option_minute_bars SET (timescaledb.compress, timescaledb.compress_segmentby = 'release_id, contract_id', timescaledb.compress_orderby = 'bar_ms');
ALTER TABLE index_minute_bars SET (timescaledb.compress, timescaledb.compress_segmentby = 'release_id, underlying', timescaledb.compress_orderby = 'bar_ms');
