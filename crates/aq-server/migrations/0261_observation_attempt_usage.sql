-- The node observation quota (Settings, observation-limits) counts the history
-- of live attempts only. observation_nodes keeps the node's retained totals,
-- which row retention returns when it deletes rows; this table splits them by
-- attempt, so the share of an attempt whose source was released (its attempt
-- ended, observation_source_releases) stops counting without deleting history.
-- Ingest adds under the node ledger lock; row retention subtracts what it
-- deletes under the same lock. A packet's byte charge is split only when the
-- packet has exactly one attempt; a mixed packet keeps counting until row
-- retention returns it. Additive: an older server ignores the table.
SET LOCAL lock_timeout = '5s';
CREATE TABLE observation_attempt_usage (
    node_id UUID NOT NULL REFERENCES observation_nodes(node_id),
    attempt_id UUID NOT NULL,
    event_count BIGINT NOT NULL DEFAULT 0 CHECK(event_count >= 0),
    charged_bytes BIGINT NOT NULL DEFAULT 0 CHECK(charged_bytes >= 0),
    PRIMARY KEY(node_id, attempt_id)
);
INSERT INTO observation_attempt_usage(node_id, attempt_id, event_count)
SELECT node_id, attempt_id, count(*) FROM observation_events GROUP BY node_id, attempt_id;
INSERT INTO observation_attempt_usage(node_id, attempt_id, charged_bytes)
SELECT node_id, attempt_ids[1], sum(charged_bytes) FROM observation_packet_retention
WHERE cardinality(attempt_ids) = 1 GROUP BY node_id, attempt_ids[1]
ON CONFLICT(node_id, attempt_id) DO UPDATE SET charged_bytes = EXCLUDED.charged_bytes;
CREATE INDEX observation_source_releases_attempt ON observation_source_releases(node_id, attempt_id);
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='261' WHERE key='state_format_version';
