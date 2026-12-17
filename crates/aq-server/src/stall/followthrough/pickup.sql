-- A reservation is not a start. Preserve the handoff across offers and
-- grants, ignoring released attempts and leaving stopped claims to recovery.
SELECT a.task_id, bool_or(a.holds_task) AS held,
       bool_or(r.report_id IS NOT NULL) AS has_report,
       bool_or(a.holds_task AND s.attempt_id IS NULL AND stop.attempt_id IS NULL) AS awaiting_start,
       max(performance_started_at(s.receipt_bytes))
           FILTER (WHERE a.holds_task AND stop.attempt_id IS NULL) AS started
FROM execution_attempts a
LEFT JOIN profiled_result_heads r USING(attempt_id)
LEFT JOIN profiled_started_receipts s USING(attempt_id)
LEFT JOIN profiled_stopped_receipts stop USING(attempt_id)
WHERE a.task_id=ANY($1) GROUP BY a.task_id
