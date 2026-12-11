CREATE TABLE supervisor_telemetry (
    conversation_id UUID NOT NULL REFERENCES supervisor_conversation_ids(conversation_id),
    sequence BIGINT GENERATED ALWAYS AS IDENTITY,
    instance_id UUID,
    event_key TEXT NOT NULL,
    at_ms BIGINT NOT NULL CHECK (at_ms > 0),
    kind TEXT NOT NULL,
    detail JSONB NOT NULL CHECK (octet_length(detail::text) <= 8192),
    PRIMARY KEY (conversation_id, sequence),
    UNIQUE (conversation_id, event_key)
);
CREATE INDEX supervisor_telemetry_time ON supervisor_telemetry(conversation_id, at_ms, sequence);

CREATE TABLE supervisor_transcript_cursor (
    conversation_id UUID PRIMARY KEY REFERENCES supervisor_conversation_ids(conversation_id),
    cli_session_id UUID NOT NULL,
    parser JSONB NOT NULL CHECK (jsonb_typeof(parser) = 'object')
);

-- Order appends to one conversation so a reader advancing its cursor never
-- skips rows from an earlier sequence that committed later.
CREATE FUNCTION append_supervisor_telemetry(conversation UUID, instance UUID, events JSONB)
RETURNS VOID LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_advisory_xact_lock(hashtextextended('aq.supervisor-telemetry/' || conversation::text, 0));
    INSERT INTO supervisor_telemetry(conversation_id, instance_id, event_key, at_ms, kind, detail)
    SELECT conversation, instance, event->>'key', (event->>'at_ms')::BIGINT, event->>'kind', event->'detail'
    FROM jsonb_array_elements(events) WITH ORDINALITY AS e(event, ordinal)
    ORDER BY ordinal
    ON CONFLICT (conversation_id, event_key) DO NOTHING;

    DELETE FROM supervisor_telemetry
    WHERE conversation_id = conversation AND sequence < (
        SELECT sequence FROM supervisor_telemetry
        WHERE conversation_id = conversation ORDER BY sequence DESC OFFSET 9999 LIMIT 1
    );
END $$;

CREATE FUNCTION observe_supervisor_digest() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    PERFORM append_supervisor_telemetry(NEW.conversation_id, NULL, jsonb_build_array(jsonb_build_object(
        'key', 'digest:' || NEW.composed_at_ms, 'at_ms', NEW.composed_at_ms, 'kind', 'digest_composed',
        'detail', jsonb_build_object('findings_digest', NEW.findings_digest, 'message_id', NEW.message_id,
                                     'wake_suppressed', NEW.message_id IS NULL))));
    RETURN NEW;
END $$;
CREATE TRIGGER observe_supervisor_digest AFTER INSERT ON supervisor_digests
FOR EACH ROW EXECUTE FUNCTION observe_supervisor_digest();

UPDATE meta SET value='268' WHERE key='state_format_version';
