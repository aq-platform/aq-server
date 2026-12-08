-- Latest owner-facing forge evidence for the exact result and repository.
-- Delivery still uses its original operation receipts and PR facts.
SET LOCAL lock_timeout = '5s';
CREATE TABLE work_delivery_observations (
    result_id uuid PRIMARY KEY,
    attempt_id uuid NOT NULL,
    project_id uuid NOT NULL,
    task_id uuid NOT NULL,
    repository_id uuid NOT NULL,
    binding_generation bigint NOT NULL,
    pull_request bigint NOT NULL,
    head text NOT NULL,
    pr_url text,
    code text CHECK (code IN ('checks_running','merge_queued','branch_missing')),
    observed_at_ms bigint NOT NULL,
    last_poll_at_ms bigint NOT NULL,
    valid_until_ms bigint,
    stale boolean NOT NULL DEFAULT false,
    checks jsonb,
    queue_position bigint,
    FOREIGN KEY (attempt_id,result_id) REFERENCES profiled_result_reports(attempt_id,report_id) ON DELETE CASCADE
);

CREATE INDEX work_review_subject ON review_subjects(report_id,project_id,workspace_id,task_id);
CREATE INDEX work_review_pending ON human_decision_requests(subject_digest,expires_at_ms) WHERE state='pending';
CREATE INDEX work_playbook_decision ON playbook_host_operations(subject_id,namespace_id,generation)
    WHERE command_name='decision.request' AND status='running';
CREATE INDEX work_delivery_run ON playbook_outbox USING gin ((engine_receipt->'runs'))
    WHERE engine_receipt ? 'result_ready';

UPDATE meta SET value='238' WHERE key='state_format_version';
