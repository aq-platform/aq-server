-- `pull_request.rerun_checks` (catalog 2.14.0) answers at once with
-- `requested`, `nothing_to_rerun` or `refused`. Neither the command nor its
-- answers could be recorded, so every result whose checks failed stayed
-- blocked after GitHub had taken the rerun. Additive: an older server keeps
-- running.
SET LOCAL lock_timeout = '5s';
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
        'research.policy.revise'
    )
);
ALTER TABLE playbook_effects DROP CONSTRAINT playbook_effects_status_check;
ALTER TABLE playbook_effects ADD CONSTRAINT playbook_effects_status_check CHECK (
    (status = 'plugin_completed' AND command_name ~ '^ext\.')
    OR (status = 'activated' AND command_name = 'work.activate')
    OR (status = 'started' AND command_name = 'research.round.start')
    OR (status = 'stopped' AND command_name = 'research.loop.stop')
    OR (status IN ('requested','nothing_to_rerun') AND command_name = 'pull_request.rerun_checks')
    OR (command_name !~ '^ext\.' AND status IN (
        'queued','refused','cancelled','accepted','pending','ensured','changed','conflict',
        'observed','incomplete','expired','too_late','indeterminate','reconciled','prepared',
        'published','routed','stale','recorded','completed','returned','held','sent','duplicate'
    ))
);
SET LOCAL lock_timeout TO DEFAULT;

UPDATE meta SET value='353' WHERE key='state_format_version';
