CREATE TABLE quote_replay_backfill (
    start_ms bigint PRIMARY KEY,
    end_ms bigint NOT NULL,
    through_id bigint NOT NULL
);

-- Other receipts and the existing observation columns remain append-only
-- even while the backfill transaction updates quote features.
CREATE FUNCTION market_archive_guard_quote_mutation() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE' AND current_setting('nivra.quote_backfill', true) = 'on'
        AND ROW(NEW.instrument_id, NEW.receipt_ms, NEW.source_ms, NEW.purpose,
                NEW.ltp, NEW.bid, NEW.ask, NEW.bid_qty, NEW.ask_qty, NEW.volume,
                NEW.lower_circuit, NEW.upper_circuit, NEW.receipt_id)
        IS NOT DISTINCT FROM
            ROW(OLD.instrument_id, OLD.receipt_ms, OLD.source_ms, OLD.purpose,
                OLD.ltp, OLD.bid, OLD.ask, OLD.bid_qty, OLD.ask_qty, OLD.volume,
                OLD.lower_circuit, OLD.upper_circuit, OLD.receipt_id)
    THEN
        RETURN NEW;
    END IF;
    RAISE EXCEPTION 'market archive evidence is append-only' USING ERRCODE = '55000';
END;
$$;

CREATE TRIGGER append_only BEFORE UPDATE OR DELETE ON quote_obs
    FOR EACH ROW EXECUTE FUNCTION market_archive_guard_quote_mutation();
