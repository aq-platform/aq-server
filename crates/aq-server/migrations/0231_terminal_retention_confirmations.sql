-- attempt.terminal_retention.confirm (protocol/terminal-retention/v1): a node's confirmation
-- that the server holds its exact stopped terminal attempt, the recorded stop and the
-- attempt's existing retention identity. One immutable record per attempt; an exact retry
-- replays it. It grants nothing and changes no claim, result, retention or completion.
CREATE TABLE profiled_terminal_retention_confirmations (
 attempt_id UUID PRIMARY KEY REFERENCES execution_attempts(attempt_id),
 node_id UUID NOT NULL REFERENCES nodes(id),
 operation_id UUID NOT NULL,
 request_digest TEXT NOT NULL CHECK(request_digest ~ '^[0-9a-f]{64}$'),
 receipt JSONB NOT NULL CHECK(octet_length(receipt::TEXT)<=8192),
 UNIQUE(node_id,operation_id),
 CHECK(receipt->>'disposition'='terminal_retention_confirmed'),
 CHECK(receipt->>'attempt_id'=attempt_id::TEXT),
 CHECK(receipt->>'node_id'=node_id::TEXT),
 CHECK(receipt->>'operation_id'=operation_id::TEXT),
 CHECK(receipt->>'request_digest'=request_digest),
 CHECK((receipt->>'recorded_at_ms')::BIGINT>0)
);
CREATE FUNCTION profiled_terminal_retention_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF TG_OP<>'INSERT' THEN RAISE EXCEPTION 'immutable terminal retention confirmation'; END IF;
 IF NOT EXISTS(SELECT 1 FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id)
   JOIN profiled_stopped_receipts s USING(attempt_id)
   WHERE a.attempt_id=NEW.attempt_id AND a.node_id=NEW.node_id AND a.kind='profiled_v1'
   AND h.state->>'status'='finished' AND h.state#>>'{stop,kind}'='stopped'
   AND h.state#>>'{stop,receipt,digest}'=NEW.receipt#>>'{stopped_receipt,digest}'
   AND encode(sha256(s.receipt_bytes),'hex')=NEW.receipt#>>'{stopped_receipt,digest}')
 THEN RAISE EXCEPTION 'terminal retention confirmation requires the recorded stop of the node''s attempt' USING ERRCODE='23514'; END IF;
 RETURN NEW;
END $$;
CREATE TRIGGER profiled_terminal_retention_guard
 BEFORE INSERT OR UPDATE OR DELETE ON profiled_terminal_retention_confirmations
 FOR EACH ROW EXECUTE FUNCTION profiled_terminal_retention_guard();

UPDATE meta SET value='231' WHERE key='state_format_version';
