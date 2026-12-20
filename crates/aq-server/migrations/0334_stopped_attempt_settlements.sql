-- A stopped attempt the worker never reported a result for kept effects
-- `unknown` and retention `pending` for good once its worker freed the slot:
-- held-slot diagnosis could no longer reach it, so only an owner abandonment
-- (which loses the lineage) could end it. The server now settles such an
-- attempt itself (`profiled_execution::stopped_settlement`) and records here
-- what it found: the terminal effects disposition (reconciled from the
-- attempt's own operation ledger, unrecoverable with the unsettled operations
-- named, or a launch refused before its harness started) and the source
-- disposition (a retained checkpoint, the task branch, the attempt's own input
-- export, or why none was retained). One row per attempt, rewritten while the
-- server still lacks a fact; worker.hold_diagnosis and attempt.show read it.
SET LOCAL lock_timeout = '5s';
CREATE TABLE stopped_attempt_settlements (
 attempt_id UUID PRIMARY KEY REFERENCES execution_attempts(attempt_id),
 task_id UUID NOT NULL,
 trigger TEXT NOT NULL CHECK(trigger IN ('slot_freed','report_overdue','launch_refused')),
 effects_disposition TEXT
  CHECK(effects_disposition IN ('reconciled','unrecoverable','launch_refused','in_flight')),
 source_disposition TEXT CHECK(octet_length(source_disposition) BETWEEN 1 AND 64),
 evidence JSONB NOT NULL
  CHECK(jsonb_typeof(evidence)='object' AND octet_length(evidence::TEXT)<=16384),
 recorded_at_ms BIGINT NOT NULL CHECK(recorded_at_ms>0),
 updated_at_ms BIGINT NOT NULL CHECK(updated_at_ms>=recorded_at_ms)
);
CREATE INDEX stopped_attempt_settlements_task ON stopped_attempt_settlements(task_id);
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='334' WHERE key='state_format_version';
