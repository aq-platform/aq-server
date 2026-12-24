-- Task aaa2b304: task.retry can release the attempt whose result a delivery
-- hold names. That result stays retained, but it is no longer the task's
-- current revision, so no release can approve it. An owner or supervisor
-- records here, once per hold and result, that it will not be delivered. The
-- row changes no branch, pull request or retained source.
CREATE TABLE delivery_admission_settlements (
    operation_id UUID PRIMARY KEY,
    hold_id UUID NOT NULL REFERENCES delivery_admission_holds,
    result_id UUID NOT NULL,
    attempt_id UUID NOT NULL,
    evidence TEXT NOT NULL CHECK (length(evidence) BETWEEN 1 AND 2048),
    actor JSONB NOT NULL,
    recorded_at_ms BIGINT NOT NULL CHECK (recorded_at_ms > 0),
    UNIQUE (hold_id, result_id)
);
CREATE INDEX delivery_admission_settlements_result ON delivery_admission_settlements(result_id);
UPDATE meta SET value='352' WHERE key='state_format_version';
