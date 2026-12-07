-- Trusted owner evidence only; worker observations cannot establish a baseline.
CREATE TABLE observation_counter_baselines (
 counter_key TEXT PRIMARY KEY CHECK(counter_key ~ '^[0-9a-f]{64}$'),
 baseline JSONB NOT NULL CHECK(octet_length(baseline::text)<=16384),
 CHECK(baseline->>'counter_key'=counter_key)
);
CREATE TRIGGER observation_counter_baseline_immutable
 BEFORE UPDATE OR DELETE ON observation_counter_baselines
 FOR EACH ROW EXECUTE FUNCTION refuse_observation_history_mutation();

UPDATE meta SET value='219' WHERE key='state_format_version';
