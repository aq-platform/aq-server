-- A handoff predecessor proven never started records no result. Its successor
-- either inherits the most recent retained result of an earlier generation
-- ('inherited'), or, when there is none, an owner task.retry settles the
-- predecessor ('owner_settled') and the successor starts from its untouched
-- retained source. One immutable receipt per predecessor.
CREATE TABLE handoff_nonstart_receipts (
  predecessor_id UUID PRIMARY KEY REFERENCES attempt_handoffs(attempt_id) ON DELETE CASCADE,
  task_id UUID NOT NULL,
  outcome TEXT NOT NULL CHECK (outcome IN ('inherited','owner_settled')),
  inherited_attempt_id UUID,
  inherited_report_id UUID,
  source_operation_id UUID,
  candidate_operation_id UUID,
  owner_operation_id UUID,
  recorded_at TIMESTAMPTZ NOT NULL,
  CHECK ((outcome = 'inherited') = (inherited_attempt_id IS NOT NULL
    AND inherited_report_id IS NOT NULL AND source_operation_id IS NOT NULL
    AND candidate_operation_id IS NOT NULL)),
  CHECK ((outcome = 'owner_settled') = (owner_operation_id IS NOT NULL))
);
CREATE INDEX handoff_nonstart_receipts_task ON handoff_nonstart_receipts(task_id);
UPDATE meta SET value='334' WHERE key='state_format_version';
