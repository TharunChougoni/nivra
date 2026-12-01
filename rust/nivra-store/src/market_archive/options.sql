-- Schema 6 makes this a hypertable on `at_ms`, so `id` carries no unique
-- constraint: TimescaleDB requires every unique index to include the time
-- column, and the identity sequence stays unique on its own.
CREATE TABLE option_evidence (
    id bigint GENERATED ALWAYS AS IDENTITY,
    session date NOT NULL,
    at_ms bigint NOT NULL CHECK (at_ms > 0),
    kind text NOT NULL CHECK (kind IN ('master','poll','held','gate','gap','capture_gap')),
    quotes integer NOT NULL CHECK (quotes >= 0),
    missing_quotes integer NOT NULL CHECK (missing_quotes >= 0),
    has_spot boolean NOT NULL,
    body jsonb NOT NULL CHECK (jsonb_typeof(body) = 'object'),
    PRIMARY KEY (session, kind, at_ms)
);

CREATE TRIGGER append_only BEFORE UPDATE OR DELETE ON option_evidence
    FOR EACH ROW EXECUTE FUNCTION market_archive_reject_mutation();
