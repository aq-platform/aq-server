-- Durable authorization and replay receipts for fresh PRs on published results.
SET LOCAL lock_timeout = '5s';
CREATE TABLE retained_pull_request_openings (
 operation_id UUID PRIMARY KEY,
 task_id UUID NOT NULL,
 report_id UUID NOT NULL REFERENCES profiled_result_reports(report_id),
 request JSONB NOT NULL CHECK(jsonb_typeof(request)='object'),
 prepared JSONB NOT NULL CHECK(jsonb_typeof(prepared)='object'),
 response JSONB CHECK(jsonb_typeof(response)='object'),
 created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX retained_pull_request_openings_pending
 ON retained_pull_request_openings(task_id) WHERE response IS NULL;
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='338' WHERE key='state_format_version';
