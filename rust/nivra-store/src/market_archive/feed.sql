-- Pushed Full-socket receipts. A REST quote row carries circuit bands, which a
-- pushed frame does not, so the two streams keep separate tables and the
-- replay reader merges them by receipt clock.
CREATE TABLE feed_obs (
    instrument_id integer NOT NULL REFERENCES instruments(id),
    receipt_ms bigint NOT NULL,
    source_ms bigint NOT NULL CHECK (source_ms >= 0),
    purpose smallint NOT NULL CHECK (purpose IN (1, 2)),
    ltp bigint NOT NULL CHECK (ltp >= 0),
    bid bigint CHECK (bid > 0),
    ask bigint CHECK (ask > 0),
    bid_qty bigint CHECK (bid_qty > 0),
    ask_qty bigint CHECK (ask_qty > 0),
    volume bigint NOT NULL CHECK (volume >= 0),
    open_interest bigint CHECK (open_interest >= 0),
    -- The provider average price in paise, like every other price here.
    session_vwap bigint
        CONSTRAINT feed_obs_session_vwap_check CHECK (session_vwap IS NULL
                                                    OR session_vwap >= 0),
    total_buy_qty bigint,
    total_sell_qty bigint,
    -- The deeper bid levels the frame carried, in the order it sent them.
    deeper_bids jsonb NOT NULL CHECK (jsonb_typeof(deeper_bids) = 'array'),
    -- See the quote table: retention proves the receipt reference itself.
    receipt_id bigint NOT NULL,
    PRIMARY KEY (instrument_id, receipt_ms, receipt_id),
    CHECK (source_ms <= receipt_ms),
    CHECK ((bid IS NULL) = (bid_qty IS NULL)),
    CHECK ((ask IS NULL) = (ask_qty IS NULL)),
    CHECK (bid <= ask)
);

SELECT create_hypertable('feed_obs', by_range('receipt_ms', 86400000::bigint));
SELECT set_integer_now_func('feed_obs', 'market_archive_now_ms');
-- Layout lives in `layout.rs` and is applied on every init.

CREATE TRIGGER append_only BEFORE UPDATE OR DELETE ON feed_obs
    FOR EACH ROW EXECUTE FUNCTION market_archive_reject_mutation();
