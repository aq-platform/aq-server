-- How long a delivery server has watched holds, kept across restarts so a
-- short restart continues the watch instead of restarting hold expiry.
-- One row per playbook namespace: when the watch began and when the server
-- was last seen watching.
SET LOCAL lock_timeout = '5s';
CREATE TABLE delivery_hold_watch (
    namespace_id uuid PRIMARY KEY,
    watching_since_ms bigint NOT NULL,
    last_seen_ms bigint NOT NULL CHECK (last_seen_ms >= watching_since_ms)
);
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='256' WHERE key='state_format_version';
