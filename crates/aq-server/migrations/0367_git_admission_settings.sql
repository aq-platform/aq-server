-- global.git_admission_limits: the admission limits the server hands to the
-- central aq-git with `service.limits`. 0 means no limit. These are aq-git's
-- own defaults, so an installation that never sets them runs as before.
CREATE TABLE git_admission_settings (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    value jsonb NOT NULL CHECK (jsonb_typeof(value) = 'object'),
    revision bigint NOT NULL DEFAULT 1
);
INSERT INTO git_admission_settings(value) VALUES ('{"max_child_waiters":64,"max_connections":64,"max_admitted_requests":64,"max_read_requests":32,"max_sync_requests":32,"max_mutation_requests":4,"max_heavy_operations":4}');

UPDATE meta SET value='367' WHERE key='state_format_version';
