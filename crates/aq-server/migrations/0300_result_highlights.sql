-- Results feed: Graph stays the task owner. A local projection of its tasks,
-- refreshed by the server's sync loop, lets highlight cards and spec progress
-- be read with one indexed query instead of a Graph walk per request.
CREATE TABLE result_task_projection (
 project_id uuid NOT NULL, task_id uuid NOT NULL,
 title text NOT NULL, labels text[] NOT NULL DEFAULT '{}', task_state text NOT NULL,
 story_points integer CHECK (story_points BETWEEN 1 AND 1000),
 live boolean NOT NULL, graph_version bigint NOT NULL,
 completed_at_ms bigint, observed_at_ms bigint NOT NULL,
 PRIMARY KEY(project_id,task_id)
);
CREATE INDEX result_task_projection_labels ON result_task_projection USING gin(labels);
-- A project's first complete scan is its baseline: tasks already completed
-- then never produce cards, so the feed starts empty.
CREATE TABLE result_projection_syncs (
 project_id uuid PRIMARY KEY, baseline_at_ms bigint NOT NULL, synced_at_ms bigint NOT NULL
);
CREATE TABLE result_highlights (
 id uuid PRIMARY KEY, kind text NOT NULL CHECK (kind IN ('milestone','spec_completed')),
 project_id uuid NOT NULL, task_id uuid, label text, labels text[] NOT NULL DEFAULT '{}',
 report_id uuid, headline text NOT NULL, summary text NOT NULL,
 media jsonb NOT NULL DEFAULT '[]', demo_url text, pull_request_url text,
 delivered_tasks jsonb NOT NULL DEFAULT '[]', delivered_key text,
 delivered_at_ms bigint NOT NULL, created_at_ms bigint NOT NULL,
 CHECK ((kind='milestone')=(task_id IS NOT NULL AND delivered_key IS NULL)),
 CHECK ((kind='spec_completed')=(label IS NOT NULL AND delivered_key IS NOT NULL))
);
CREATE UNIQUE INDEX result_highlights_milestone ON result_highlights(task_id) WHERE kind='milestone';
CREATE UNIQUE INDEX result_highlights_spec ON result_highlights(project_id,label,delivered_key) WHERE kind='spec_completed';
CREATE INDEX result_highlights_feed ON result_highlights(delivered_at_ms DESC,id DESC);
CREATE INDEX result_highlights_project_feed ON result_highlights(project_id,delivered_at_ms DESC,id DESC);
-- The per-attempt feed pages in SQL; these keep its newest-first pages indexed.
CREATE INDEX result_presentation_report ON result_presentations(report_id) WHERE report_id IS NOT NULL;
CREATE INDEX result_feed_task ON result_revision_pins(task_id,submitted_at_ms DESC,report_id DESC);
CREATE INDEX result_feed_family ON result_revision_pins(result_id);
CREATE INDEX result_feed_project ON result_revision_pins(project_id,submitted_at_ms DESC,report_id DESC);
CREATE INDEX result_reports_supersedes ON profiled_result_reports(supersedes) WHERE supersedes IS NOT NULL;
CREATE TABLE result_feed_settings (
 singleton boolean PRIMARY KEY DEFAULT true CHECK(singleton), revision bigint NOT NULL DEFAULT 1,
 value jsonb NOT NULL
);
INSERT INTO result_feed_settings(value) VALUES ('{"progress_window_ms":604800000,"sync_interval_ms":60000,"sync_page_size":50,"review_scan_limit":1000}');

UPDATE meta SET value='300' WHERE key='state_format_version';
