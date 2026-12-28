WITH input AS MATERIALIZED (
    SELECT * FROM jsonb_to_recordset($1) AS x(
        operation_id UUID, task_id UUID, reason TEXT, cause TEXT, observed_at_ms BIGINT, assembly JSONB,
        attempt_id UUID, generation BIGINT, eligible_at_ms BIGINT, claimed_at_ms BIGINT
    )
), observed AS MATERIALIZED (
    -- One observation per poll, task and reason, as each poll decides once.
    SELECT DISTINCT ON (operation_id, task_id, reason)
           operation_id, coalesce(task_id, '00000000-0000-0000-0000-000000000000') AS task_id,
           reason, coalesce(cause, '') AS cause, observed_at_ms,
           observed_at_ms / 60000 * 60000 AS minute_ms, assembly
    FROM input
    WHERE operation_id IS NOT NULL AND observed_at_ms >= $2
    ORDER BY operation_id, task_id, reason, observed_at_ms
), expired_decisions AS (
    -- A row seen again in this batch is updated below, never deleted.
    DELETE FROM performance_scheduling_decisions
    WHERE last_seen_at_ms < $2
      AND (task_id, reason, cause) NOT IN (SELECT task_id, reason, cause FROM observed)
), expired_counts AS (
    DELETE FROM performance_scheduling_minute WHERE minute_ms < $2
), expired_examples AS (
    DELETE FROM performance_scheduling_examples WHERE minute_ms < $2
), expired_timings AS (
    DELETE FROM performance_scheduling_timings WHERE claimed_at_ms < $2
), decisions AS (
    -- One row per task, reason and cause: a repeat counts and moves its last-seen time.
    INSERT INTO performance_scheduling_decisions AS d
        (task_id, reason, cause, count, first_seen_at_ms, last_seen_at_ms)
    SELECT task_id, reason, cause, count(*), min(observed_at_ms), max(observed_at_ms)
    FROM observed GROUP BY task_id, reason, cause
    ON CONFLICT (task_id, reason, cause) DO UPDATE
    SET count = d.count + excluded.count,
        first_seen_at_ms = least(d.first_seen_at_ms, excluded.first_seen_at_ms),
        last_seen_at_ms = greatest(d.last_seen_at_ms, excluded.last_seen_at_ms)
), timings AS (
    INSERT INTO performance_scheduling_timings
        (attempt_id, task_id, generation, eligible_at_ms, claimed_at_ms)
    SELECT attempt_id, task_id, generation, eligible_at_ms, claimed_at_ms
    FROM input
    WHERE attempt_id IS NOT NULL AND claimed_at_ms >= $2
    ON CONFLICT DO NOTHING
), examples AS (
    SELECT o.*,
           row_number() OVER (PARTITION BY minute_ms ORDER BY o.observed_at_ms DESC, o.task_id, o.reason) AS rank
    FROM observed o
    WHERE o.task_id <> '00000000-0000-0000-0000-000000000000'
), sample AS (
    INSERT INTO performance_scheduling_examples (minute_ms, example)
    SELECT minute_ms, jsonb_agg(jsonb_strip_nulls(jsonb_build_object('task_id', task_id, 'reason', reason,
                                  'observed_at_ms', observed_at_ms, 'assembly', assembly)) ORDER BY rank)
    FROM examples WHERE rank <= 8 GROUP BY minute_ms
    ON CONFLICT (minute_ms) DO UPDATE
    SET example = (
        SELECT jsonb_agg(item ORDER BY rank)
        FROM (
            SELECT item, row_number() OVER (ORDER BY (item->>'observed_at_ms')::BIGINT DESC,
                                            item->>'task_id', item->>'reason') AS rank
            FROM jsonb_array_elements(excluded.example || performance_scheduling_examples.example) item
            ORDER BY rank LIMIT 8
        ) latest
    )
)
INSERT INTO performance_scheduling_minute (minute_ms, reason, count)
SELECT minute_ms, reason, count(*) FROM observed GROUP BY minute_ms, reason
UNION ALL SELECT $3, 'dropped_observation', $4 WHERE $4 > 0
ON CONFLICT (minute_ms, reason) DO UPDATE
SET count = performance_scheduling_minute.count + excluded.count;
