-- Recorded corporate actions. One row states one dated action the operator
-- imported from a source; nothing here is inferred from a price series.
CREATE TABLE corporate_actions (
    instrument_id integer NOT NULL REFERENCES instruments(id),
    ex_date date NOT NULL,
    -- 1 split, 2 bonus, 3 dividend, the same order as action_kind().
    kind smallint NOT NULL CHECK (kind IN (1, 2, 3)),
    -- A split or bonus: `ratio_before` shares became `ratio_after`.
    ratio_before integer CHECK (ratio_before > 0),
    ratio_after integer CHECK (ratio_after > 0),
    -- A dividend: cash per share, in paise, as the source stated it.
    amount_paise bigint CHECK (amount_paise > 0),
    source text NOT NULL CHECK (source <> '' AND length(source) <= 256),
    payload_sha256 bytea NOT NULL CHECK (octet_length(payload_sha256) = 32),
    recorded_ms bigint NOT NULL CHECK (recorded_ms >= 0),
    PRIMARY KEY (instrument_id, ex_date, kind),
    CHECK ((kind = 3) = (amount_paise IS NOT NULL)),
    CHECK ((kind <> 3) = (ratio_before IS NOT NULL AND ratio_after IS NOT NULL)),
    CHECK (ratio_before IS NULL OR ratio_before <> ratio_after)
);
CREATE INDEX corporate_actions_ex_date ON corporate_actions (ex_date, instrument_id);
CREATE TRIGGER append_only BEFORE UPDATE OR DELETE ON corporate_actions
    FOR EACH ROW EXECUTE FUNCTION market_archive_reject_mutation();
