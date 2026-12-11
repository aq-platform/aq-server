-- Pin the workspace and exact Graph requests before posting the first chunk.
-- The batch spec remains the policy input. Older rows have no posting plan.
ALTER TABLE research_batches ADD COLUMN graph_plan JSONB;

CREATE UNIQUE INDEX research_batches_one_open ON research_batches (loop_id) WHERE state <> 'finished';

UPDATE meta SET value='266' WHERE key='state_format_version';
