-- Research loops (epic research-loops, task B2): a loop runs one playbook
-- policy source for one project; each stage of a round is a batch of tasks
-- created by one server operation; each task of a batch has a row here.
-- The server gives stages, scores and stop rules no meaning: `stage` is the
-- policy's label and a score is a finite number ranked by `direction`.
-- Additive: new tables only. Used by aq-server's `research_loops` feature; the
-- tables ship unconditionally.
CREATE TABLE research_loops (
    id UUID PRIMARY KEY,
    project_id UUID NOT NULL,
    source_id TEXT NOT NULL REFERENCES playbook_sources(id),
    state TEXT NOT NULL CHECK (state IN ('running', 'stopped')),
    direction TEXT NOT NULL CHECK (direction IN ('higher_is_better', 'lower_is_better')),
    round BIGINT NOT NULL DEFAULT 0 CHECK (round BETWEEN 0 AND 4294967295),
    best_score DOUBLE PRECISION CHECK (best_score NOT IN ('NaN', 'Infinity', '-Infinity')),
    best_task UUID,
    rounds_since_improvement BIGINT NOT NULL DEFAULT 0
        CHECK (rounds_since_improvement BETWEEN 0 AND 4294967295),
    created_at TIMESTAMPTZ NOT NULL,
    stopped_at TIMESTAMPTZ,
    CHECK ((best_score IS NULL) = (best_task IS NULL)),
    CHECK ((state = 'stopped') = (stopped_at IS NOT NULL))
);
-- One running loop per project.
CREATE UNIQUE INDEX research_loops_one_running ON research_loops (project_id) WHERE state = 'running';

-- `creating` while its chunks of tasks are being posted, `running` once all
-- are, `finished` when every task is terminal or at `deadline_at`, whichever
-- is first (a batch can finish by its deadline while still creating).
-- `finished_event_at` records when the finish was announced to the playbook.
CREATE TABLE research_batches (
    id UUID PRIMARY KEY,
    loop_id UUID NOT NULL REFERENCES research_loops(id),
    round BIGINT NOT NULL CHECK (round BETWEEN 0 AND 4294967295),
    stage TEXT NOT NULL CHECK (octet_length(stage) BETWEEN 1 AND 256),
    state TEXT NOT NULL CHECK (state IN ('creating', 'running', 'finished')),
    deadline_at TIMESTAMPTZ NOT NULL,
    -- The aq_research::plan::BatchSpec the batch was planned from.
    spec JSONB NOT NULL CHECK (jsonb_typeof(spec) = 'object'),
    chunks_total INTEGER NOT NULL CHECK (chunks_total >= 1),
    chunks_posted INTEGER NOT NULL DEFAULT 0 CHECK (chunks_posted BETWEEN 0 AND chunks_total),
    created_at TIMESTAMPTZ NOT NULL,
    finished_at TIMESTAMPTZ,
    finished_event_at TIMESTAMPTZ,
    CHECK (state <> 'running' OR chunks_posted = chunks_total),
    CHECK ((state = 'finished') = (finished_at IS NOT NULL)),
    CHECK (finished_event_at IS NULL OR state = 'finished')
);
CREATE INDEX research_batches_loop ON research_batches (loop_id, round);
CREATE INDEX research_batches_open_deadline ON research_batches (deadline_at) WHERE state <> 'finished';

-- One row per planned task (aq_research::plan::PlannedTask). A score task
-- scores its pair's run and starts from its commit; its score is the only
-- one the server accepts for that run.
CREATE TABLE research_tasks (
    task_id UUID PRIMARY KEY,
    batch_id UUID NOT NULL REFERENCES research_batches(id),
    item_index BIGINT NOT NULL CHECK (item_index BETWEEN 0 AND 4294967295),
    kind TEXT NOT NULL CHECK (kind IN ('run', 'score')),
    pair_run UUID REFERENCES research_tasks(task_id),
    base_task UUID,
    state TEXT NOT NULL CHECK (state IN ('pending', 'finished', 'failed', 'cancelled')),
    score DOUBLE PRECISION CHECK (score NOT IN ('NaN', 'Infinity', '-Infinity')),
    UNIQUE (batch_id, item_index, kind),
    CHECK ((kind = 'score') = (pair_run IS NOT NULL)),
    CHECK (kind <> 'score' OR base_task = pair_run),
    CHECK (score IS NULL OR (kind = 'score' AND state = 'finished'))
);
CREATE UNIQUE INDEX research_tasks_one_score_per_run ON research_tasks (pair_run) WHERE pair_run IS NOT NULL;

UPDATE meta SET value='226' WHERE key='state_format_version';
