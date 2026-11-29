-- Host catalog 2.10.0's asynchronous `branch.renumber_migrations` (task
-- e8fd200b) on the bridge tables, like the other delivery commands (0146):
-- one accepted effect row and one running host operation, completed by
-- `aq.delivery.completed`. Without it the effect's insert failed the command
-- check, so no renumbering could be admitted (live 2026-11-29). Its
-- completion outcomes (published, passed, conflict, not_mergeable, refused)
-- are already operation statuses. Additive: an older server keeps running.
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
        'pull_request.merge','pull_request.close','work.activate',
        'environment.build','environment.admit','branch.renumber_migrations'
    )
);
ALTER TABLE playbook_host_operations DROP CONSTRAINT playbook_host_operations_command_name_check;
ALTER TABLE playbook_host_operations ADD CHECK (command_name IN ('judgment.request','check.request','work.ensure','decision.request','judgment.assess','main.sync','branch.publish','pull_request.open','pull_request.await_checks','pull_request.merge','pull_request.close','environment.build','environment.admit','branch.renumber_migrations'));
SET LOCAL lock_timeout TO DEFAULT;

UPDATE meta SET value='199' WHERE key='state_format_version';
