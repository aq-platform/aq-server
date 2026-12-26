-- Host catalog 2.15.0's self-healing commands and recovery events (task
-- 3924b7cf). Additive: an older server keeps running.
SET LOCAL lock_timeout = '5s';

-- server.deploy, worker.rollout.start, worker.slot.release,
-- worker.slot.recover and owner.escalate answer at once on the bridge tables:
-- `requested` (`escalated` for owner.escalate) or `refused`. The effect row
-- is the playbook's audit receipt.
ALTER TABLE playbook_effects DROP CONSTRAINT playbook_effects_command_name_check;
ALTER TABLE playbook_effects ADD CHECK (
    command_name ~ '^ext\.[a-z][a-z0-9_]{1,31}\..+$'
    OR command_name IN (
        'message.send','decision.request','context.read','work.ensure','work.change',
        'operation.cancel','findings.reconcile','judgment.request','check.request',
        'candidate.prepare','candidate.publish','work.read','work.route','work.unroutable',
        'judgment.assess','work.complete','work.return','work.hold','supervisor.notify',
        'main.sync','branch.publish','pull_request.open','pull_request.await_checks',
        'pull_request.merge','pull_request.close','pull_request.rerun_checks','work.activate',
        'environment.build','environment.admit','branch.renumber_migrations',
        'research.batch.start','research.round.start','research.loop.stop',
        'research.policy.revise',
        'server.deploy','worker.rollout.start','worker.slot.release',
        'worker.slot.recover','owner.escalate'
    )
);
ALTER TABLE playbook_effects DROP CONSTRAINT playbook_effects_status_check;
ALTER TABLE playbook_effects ADD CONSTRAINT playbook_effects_status_check CHECK (
    (status = 'plugin_completed' AND command_name ~ '^ext\.')
    OR (status = 'activated' AND command_name = 'work.activate')
    OR (status = 'started' AND command_name = 'research.round.start')
    OR (status = 'stopped' AND command_name = 'research.loop.stop')
    OR (status IN ('requested','nothing_to_rerun') AND command_name = 'pull_request.rerun_checks')
    OR (status = 'requested' AND command_name IN (
        'server.deploy','worker.rollout.start','worker.slot.release','worker.slot.recover'))
    OR (status = 'escalated' AND command_name = 'owner.escalate')
    OR (command_name !~ '^ext\.' AND status IN (
        'queued','refused','cancelled','accepted','pending','ensured','changed','conflict',
        'observed','incomplete','expired','too_late','indeterminate','reconciled','prepared',
        'published','routed','stale','recorded','completed','returned','held','sent','duplicate'
    ))
);

-- A playbook's deploy or rollout is recorded beside the owner's and the
-- supervisor's, by who it ran as (the namespace owner) and `playbook`.
ALTER TABLE server_operations DROP CONSTRAINT server_operations_requested_via_check;
ALTER TABLE server_operations ADD CONSTRAINT server_operations_requested_via_check
    CHECK (requested_via IN ('owner', 'supervisor', 'playbook'));
ALTER TABLE worker_rollouts DROP CONSTRAINT worker_rollouts_requested_via_check;
ALTER TABLE worker_rollouts ADD CONSTRAINT worker_rollouts_requested_via_check
    CHECK (requested_via IN ('owner', 'supervisor', 'playbook'));
SET LOCAL lock_timeout TO DEFAULT;

-- What a namespace last sent of `aq.recovery.failure_signature` (key: the
-- signature) and `aq.recovery.no_progress` (key: the episode). A signature
-- is sent again once `repair_failure_window_ms` has passed since; an episode
-- is sent once.
CREATE TABLE playbook_recovery_signals (
    namespace_id UUID NOT NULL,
    generation BIGINT NOT NULL,
    signal TEXT NOT NULL CHECK (signal IN ('failure_signature', 'no_progress')),
    key TEXT NOT NULL,
    emitted_at_ms BIGINT NOT NULL,
    PRIMARY KEY (namespace_id, generation, signal, key),
    FOREIGN KEY (namespace_id, generation) REFERENCES playbook_namespaces(namespace_id, generation)
);

UPDATE meta SET value='387' WHERE key='state_format_version';
