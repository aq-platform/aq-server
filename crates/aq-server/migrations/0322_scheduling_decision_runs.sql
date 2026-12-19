-- One scheduling decision row per task and reason, with a count and the first
-- and last time it was seen, instead of one row per poll (one task had
-- written 138,418 identical rows). The per-minute counts and examples are
-- unchanged. task_id is the nil UUID for a decision that names no task.
SET LOCAL lock_timeout = '5s';

ALTER TABLE performance_scheduling_decisions RENAME TO performance_scheduling_polls_0322;
ALTER INDEX performance_scheduling_decisions_age RENAME TO performance_scheduling_polls_0322_age;

CREATE TABLE performance_scheduling_decisions (
    task_id UUID NOT NULL,
    reason TEXT NOT NULL CHECK (length(reason) BETWEEN 1 AND 96),
    count BIGINT NOT NULL CHECK (count > 0),
    first_seen_at_ms BIGINT NOT NULL,
    last_seen_at_ms BIGINT NOT NULL CHECK (last_seen_at_ms >= first_seen_at_ms),
    PRIMARY KEY (task_id, reason)
);
CREATE INDEX performance_scheduling_decisions_age ON performance_scheduling_decisions (last_seen_at_ms);

INSERT INTO performance_scheduling_decisions (task_id, reason, count, first_seen_at_ms, last_seen_at_ms)
SELECT task_id, reason, count(*), min(observed_at_ms), max(observed_at_ms)
FROM performance_scheduling_polls_0322
GROUP BY task_id, reason;

DROP TABLE performance_scheduling_polls_0322;

UPDATE meta SET value='322' WHERE key='state_format_version';
