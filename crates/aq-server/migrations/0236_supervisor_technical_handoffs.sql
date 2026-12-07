-- The question and its relay registration commit together. The destination
-- comment and the question's answer receipt commit together on delivery.
CREATE TABLE supervisor_technical_handoffs (
    decision_id uuid PRIMARY KEY REFERENCES question_decisions(decision_id) ON DELETE CASCADE,
    source_comment_id uuid NOT NULL,
    publication_generation bigint NOT NULL DEFAULT 0,
    next_check_ms bigint,
    refusal text
);
CREATE INDEX supervisor_handoff_due ON supervisor_technical_handoffs(next_check_ms)
    WHERE next_check_ms IS NOT NULL;
CREATE INDEX supervisor_handoff_source ON supervisor_technical_handoffs(source_comment_id)
    WHERE next_check_ms IS NOT NULL;

CREATE TRIGGER followthrough_new_handoff AFTER INSERT ON supervisor_technical_handoffs
    FOR EACH ROW EXECUTE FUNCTION wake_supervisor_followthrough();

CREATE FUNCTION wake_supervisor_handoff_source() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE supervisor_technical_handoffs
        SET next_check_ms=0,publication_generation=publication_generation+1
        WHERE source_comment_id=NEW.comment_id AND next_check_ms IS NOT NULL;
    IF FOUND THEN
        PERFORM pg_notify('supervisor_followthrough', '');
    END IF;
    RETURN NULL;
END;
$$;
CREATE TRIGGER followthrough_handoff_source AFTER INSERT OR UPDATE OF revision ON task_comments
    FOR EACH ROW EXECUTE FUNCTION wake_supervisor_handoff_source();

UPDATE meta SET value='236' WHERE key='state_format_version';
