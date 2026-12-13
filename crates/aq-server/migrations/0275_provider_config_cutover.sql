-- The original credential policy stays on the provider account record.
ALTER TABLE provider_records ADD COLUMN imported_credential jsonb;

-- The singleton marks completed import, including for an empty vault.
-- Definition references are in configuration order, and their exact bodies
-- are retained with the other provider definitions.
CREATE TABLE provider_config_cutover (
    singleton boolean PRIMARY KEY DEFAULT TRUE CHECK (singleton),
    harnesses jsonb NOT NULL CHECK (jsonb_typeof(harnesses) = 'array'),
    sources jsonb NOT NULL CHECK (jsonb_typeof(sources) = 'array'),
    definitions jsonb NOT NULL CHECK (jsonb_typeof(definitions) = 'array')
);

UPDATE meta SET value='275' WHERE key='state_format_version';
