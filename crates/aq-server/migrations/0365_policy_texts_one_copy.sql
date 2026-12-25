-- The delivery and routing texts live once, on their playbook sources (spec
-- 0023). A source whose text was never copied takes the Settings one first.
SET LOCAL lock_timeout = '5s';
UPDATE playbook_sources s SET description_markdown=
    CASE s.id WHEN 'delivery' THEN r.delivery_markdown ELSE r.routing_markdown END
  FROM role_settings r
 WHERE r.singleton AND s.id IN ('delivery','routing') AND s.description_markdown IS NULL;
ALTER TABLE role_settings
    DROP COLUMN routing_markdown, DROP COLUMN routing_revision,
    DROP COLUMN delivery_markdown, DROP COLUMN delivery_revision;
UPDATE meta SET value='365' WHERE key='state_format_version';
