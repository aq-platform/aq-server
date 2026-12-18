-- Research loops (epic research-loops, task B8): host catalog 2.11.0's
-- research commands on the bridge tables, and the queue of rounds a loop
-- starts. Additive: an older server keeps running. Used by aq-server's
-- `research_loops` feature; the changes ship unconditionally.
SET LOCAL lock_timeout = '5s';

-- `research.batch.start` is asynchronous like the delivery commands (0146,
-- 0200): one accepted effect row and one running host operation, completed
-- by `aq.research.batch_completed` with `finished` or `timed_out`. The other
-- three answer at once: `started` (research.round.start), `stopped`
-- (research.loop.stop), `completed` (research.policy.revise) or `refused`.
ALTER TABLE playbook_effects DROP CONSTRAINT playbook_effects_command_name_check;
ALTER TABLE playbook_effects ADD CHECK (
    command_name ~ '^ext\.[a-z][a-z0-9_]{1,31}\..+$'
    OR command_name IN (
        'message.send','decision.request','context.read','work.ensure','work.change',
        'operation.cancel','findings.reconcile','judgment.request','check.request',
        'candidate.prepare','candidate.publish','work.read','work.route','work.unroutable',
        'judgment.assess','work.complete','work.return','work.hold','supervisor.notify',
        'main.sync','branch.publish','pull_request.open','pull_request.await_checks',
        'pull_request.merge','pull_request.close','work.activate',
        'environment.build','environment.admit','branch.renumber_migrations',
        'research.batch.start','research.round.start','research.loop.stop',
        'research.policy.revise'
    )
);
ALTER TABLE playbook_effects DROP CONSTRAINT playbook_effects_status_check;
ALTER TABLE playbook_effects ADD CONSTRAINT playbook_effects_status_check CHECK (
    (status = 'plugin_completed' AND command_name ~ '^ext\.')
    OR (status = 'activated' AND command_name = 'work.activate')
    OR (status = 'started' AND command_name = 'research.round.start')
    OR (status = 'stopped' AND command_name = 'research.loop.stop')
    OR (command_name !~ '^ext\.' AND status IN (
        'queued','refused','cancelled','accepted','pending','ensured','changed','conflict',
        'observed','incomplete','expired','too_late','indeterminate','reconciled','prepared',
        'published','routed','stale','recorded','completed','returned','held','sent','duplicate'
    ))
);
ALTER TABLE playbook_host_operations DROP CONSTRAINT playbook_host_operations_command_name_check;
ALTER TABLE playbook_host_operations ADD CHECK (command_name IN ('judgment.request','check.request','work.ensure','decision.request','judgment.assess','main.sync','branch.publish','pull_request.open','pull_request.await_checks','pull_request.merge','pull_request.close','environment.build','environment.admit','branch.renumber_migrations','research.batch.start'));
ALTER TABLE playbook_host_operations DROP CONSTRAINT playbook_host_operations_status_check;
ALTER TABLE playbook_host_operations ADD CHECK (status IN ('running','assessed','failed','refused','passed','infrastructure_failure','completed','approved','rejected','expired','synced','published','conflict','opened','closed','timeout','merged','not_mergeable','unchanged','built','admitted','finished','timed_out'));
SET LOCAL lock_timeout TO DEFAULT;

-- Each round a loop starts, by the owner's `research.loop.start` or a
-- policy's `research.round.start`. The driver sends its
-- `aq.research.round_started` once (`announced_at`), with the loop's facts
-- as they were when the round was started. One request (`operation_id`)
-- starts at most one round.
CREATE TABLE research_rounds (
    loop_id UUID NOT NULL REFERENCES research_loops(id),
    round BIGINT NOT NULL CHECK (round BETWEEN 1 AND 4294967295),
    operation_id UUID NOT NULL UNIQUE,
    best_score DOUBLE PRECISION CHECK (best_score NOT IN ('NaN', 'Infinity', '-Infinity')),
    best_task UUID,
    rounds_since_improvement BIGINT NOT NULL
        CHECK (rounds_since_improvement BETWEEN 0 AND 4294967295),
    requested_at TIMESTAMPTZ NOT NULL,
    announced_at TIMESTAMPTZ,
    PRIMARY KEY (loop_id, round),
    CHECK ((best_score IS NULL) = (best_task IS NULL))
);
CREATE INDEX research_rounds_unannounced ON research_rounds (requested_at) WHERE announced_at IS NULL;

UPDATE meta SET value='307' WHERE key='state_format_version';
