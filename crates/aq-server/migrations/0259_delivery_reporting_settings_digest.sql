-- Keep the settings request identity with the immutable delivery preference
-- so retries can distinguish supervisors after the rolling journal prunes an entry.
ALTER TABLE performance_delivery_definitions
    ADD COLUMN settings_request_digest TEXT;
UPDATE meta SET value='259' WHERE key='state_format_version';
