-- The API upload limit is an owner Setting (global.provider_limits).
ALTER TABLE provider_record_settings ADD COLUMN login_max_bytes integer NOT NULL DEFAULT 65536
    CHECK (login_max_bytes BETWEEN 1 AND 65536);
UPDATE meta SET value='275' WHERE key='state_format_version';
