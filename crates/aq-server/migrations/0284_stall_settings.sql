-- The application seeds this row once from workers.harness_silence_secs.
-- Leaving it empty here preserves the deployed TOML value on upgrade.
CREATE TABLE stall_settings (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    value jsonb NOT NULL CHECK (jsonb_typeof(value) = 'object'),
    revision bigint NOT NULL DEFAULT 1
);

UPDATE meta SET value='284' WHERE key='state_format_version';
