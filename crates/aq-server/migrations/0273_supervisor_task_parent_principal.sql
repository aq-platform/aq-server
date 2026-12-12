-- The supervisor machine route registers task.parent.set (set, replace or clear a
-- task's parent), but the journal check below still admitted only the kinds of
-- migration 177 for a supervisor session, so the journal insert failed and the
-- action was refused with 503 before the Graph write. The supervisor domain now
-- admits exactly the kinds its registry serves; the other branches are unchanged.
ALTER TABLE dashboard_operations DROP CONSTRAINT dashboard_operation_principal;
ALTER TABLE dashboard_operations ADD CONSTRAINT dashboard_operation_principal CHECK (
 (owner_id IS NOT NULL AND owner_id=principal_id AND supervisor_session_id IS NULL)
 OR (owner_id IS NULL AND supervisor_session_id IS NOT NULL AND supervisor_session_id=principal_id
     AND kind IN ('task.create','task.graph.create','task.edit','task.reprioritize','task.role.set',
                  'task.route.set','task.route.clear','task.dependency.add','task.dependency.remove',
                  'task.parent.set'))
 OR (owner_id IS NULL AND supervisor_session_id IS NULL
     AND kind IN ('task.create','task.graph.create','task.edit','task.cancel','task.dependency.add','task.dependency.remove'))
);
UPDATE meta SET value='273' WHERE key='state_format_version';
