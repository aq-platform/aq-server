-- Launch health belongs to a node and harness, not to a task. A launch failure
-- on the pair (a worker's launch-failure report, a stop before the agent's
-- first turn, a verified nonstart) adds one to its streak and keeps the error;
-- a result with an agent turn deletes the row. A streak counts only under one
-- worker boot and build: a failure under another starts it again at one, and
-- the scheduler ignores a row whose boot or build is no longer the node's.
-- At the streak limit Setting the scheduler gives the pair one offer at a
-- time, spaced by the launch retry backoff Setting from the latest failure.
-- `notified` is set once the project supervisor was told about this streak.
CREATE TABLE node_harness_launch_health(
 node_id UUID NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
 harness TEXT NOT NULL CHECK(octet_length(harness) BETWEEN 1 AND 128),
 boot_id UUID NOT NULL,
 worker_build TEXT NOT NULL,
 streak INTEGER NOT NULL CHECK(streak>=1),
 last_attempt_id UUID NOT NULL,
 last_error TEXT NOT NULL CHECK(octet_length(last_error) BETWEEN 1 AND 1100),
 last_failed_at_ms BIGINT NOT NULL CHECK(last_failed_at_ms>0),
 notified BOOLEAN NOT NULL DEFAULT FALSE,
 PRIMARY KEY(node_id,harness));

UPDATE meta SET value='327' WHERE key='state_format_version';
