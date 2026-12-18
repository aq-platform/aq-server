-- Admit the explicit supervisor cross-project dependency action kinds.
ALTER TABLE dashboard_operations DROP CONSTRAINT dashboard_operation_principal;
ALTER TABLE dashboard_operations ADD CONSTRAINT dashboard_operation_principal CHECK (
 (owner_id IS NOT NULL AND owner_id=principal_id AND supervisor_session_id IS NULL)
 OR (owner_id IS NULL AND supervisor_session_id IS NOT NULL AND supervisor_session_id=principal_id
     AND kind IN ('task.create','task.graph.create','task.edit','task.reprioritize','task.role.set',
                  'task.route.set','task.route.clear','task.dependency.add','task.dependency.remove',
                  'task.parent.set','task.dependency.cross_project.add',
                  'task.dependency.cross_project.remove'))
 OR (owner_id IS NULL AND supervisor_session_id IS NULL
     AND kind IN ('task.create','task.graph.create','task.edit','task.cancel','task.dependency.add','task.dependency.remove'))
);
UPDATE meta SET value='311' WHERE key='state_format_version';
