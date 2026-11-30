CREATE TABLE session_universes (
    session date PRIMARY KEY,
    instruments jsonb NOT NULL CHECK (jsonb_typeof(instruments) = 'array' AND jsonb_array_length(instruments) BETWEEN 1 AND 20000)
);

CREATE TRIGGER append_only BEFORE UPDATE OR DELETE ON session_universes
    FOR EACH ROW EXECUTE FUNCTION market_archive_reject_mutation();
