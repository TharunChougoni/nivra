-- Retention deletes evidence rows only inside a maintenance session that
-- opens it explicitly. Every other session, including the controller, keeps
-- the archive append-only.
CREATE OR REPLACE FUNCTION market_archive_prune_mutation() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' AND current_setting('nivra.archive_retention', true) = 'on' THEN
        RETURN OLD;
    END IF;
    RAISE EXCEPTION 'market archive evidence is append-only' USING ERRCODE = '55000';
END;
$$;

DROP TRIGGER IF EXISTS append_only ON receipts;
CREATE TRIGGER append_only BEFORE UPDATE OR DELETE ON receipts
    FOR EACH ROW EXECUTE FUNCTION market_archive_prune_mutation();
DROP TRIGGER IF EXISTS append_only ON session_universes;
CREATE TRIGGER append_only BEFORE UPDATE OR DELETE ON session_universes
    FOR EACH ROW EXECUTE FUNCTION market_archive_prune_mutation();

-- Retention walks old receipts by arrival time and proves its own reference
-- on the one table the quote streams cannot prove by chunk boundary.
CREATE INDEX IF NOT EXISTS receipts_received ON receipts (received_ms);
CREATE INDEX IF NOT EXISTS book_quote_imports_receipt
    ON book_quote_imports (receipt_id);

-- A compressed chunk cannot answer a per-row key-share check, so a receipt
-- foreign key would rescan every retained quote chunk for each receipt a
-- bounded retention run releases. Retention proves the reference with one
-- anti-join scan instead: it only releases a receipt older than the start of
-- every remaining quote and pushed-feed chunk. The other receipt references
-- (candles, coverage, imported book quotes) keep their foreign keys, and any
-- reader that meets a missing reference names it instead of guessing.
ALTER TABLE quote_obs DROP CONSTRAINT IF EXISTS quote_obs_receipt_id_fkey;
ALTER TABLE feed_obs DROP CONSTRAINT IF EXISTS feed_obs_receipt_id_fkey;
