-- Task daa6cfd5: a merge gate that withdraws an AQ-enqueued pull request from
-- the forge's merge queue leaves a durable record that supervisors can read.
-- GitHub reports such a removal as "manual", the same as an owner's or a
-- supervisor's dequeue, so only this record tells them apart.
CREATE TABLE delivery_queue_withdrawals (
 -- The pull_request.merge operation that enqueued and then withdrew the entry.
 operation_id UUID NOT NULL,
 -- GitHub's enqueuedAt (ms) of the withdrawn entry: one record per entry.
 enqueued_at_ms BIGINT NOT NULL,
 project_id UUID NOT NULL,
 task_id UUID NOT NULL,
 attempt_id UUID NOT NULL,
 result_id UUID NOT NULL,
 result_revision TEXT,
 task_version BIGINT NOT NULL,
 pull_request BIGINT NOT NULL CHECK (pull_request > 0),
 head TEXT NOT NULL CHECK (octet_length(head) BETWEEN 1 AND 128),
 reason TEXT NOT NULL CHECK (octet_length(reason) BETWEEN 1 AND 128),
 -- Whether delivery can re-enqueue the same head by itself once the hold clears.
 transient BOOLEAN NOT NULL,
 withdrawn_at_ms BIGINT NOT NULL,
 resolved_at_ms BIGINT,
 resolution TEXT CHECK (resolution IN ('re_enqueued')),
 CHECK ((resolved_at_ms IS NULL) = (resolution IS NULL)),
 PRIMARY KEY (operation_id, enqueued_at_ms)
);
CREATE INDEX delivery_queue_withdrawals_task ON delivery_queue_withdrawals(task_id, withdrawn_at_ms);
UPDATE meta SET value='357' WHERE key='state_format_version';
