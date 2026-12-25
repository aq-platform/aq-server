-- The AQ base template and the builder nodes are the Setting
-- `global.environments`, set by an owner or the global supervisor. They were
-- the server config's `[environment_base]` table and `template-build` worker
-- group, which only a host operator could change, with a restart.
CREATE TABLE environment_settings (
    singleton boolean PRIMARY KEY DEFAULT TRUE CHECK (singleton),
    value jsonb NOT NULL DEFAULT '{"base":null,"builders":[]}',
    revision bigint NOT NULL DEFAULT 0
);
INSERT INTO environment_settings DEFAULT VALUES;
UPDATE meta SET value='369' WHERE key='state_format_version';
