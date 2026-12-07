-- Latest safe diagnostic for this accepted generation.
CREATE TABLE profiled_phase_prepare_failures (
 attempt_id uuid PRIMARY KEY REFERENCES profiled_v2_accepts(attempt_id) ON DELETE CASCADE,
 failure jsonb NOT NULL CHECK (octet_length(failure::text) <= 256)
);

UPDATE meta SET value='238' WHERE key='state_format_version';
