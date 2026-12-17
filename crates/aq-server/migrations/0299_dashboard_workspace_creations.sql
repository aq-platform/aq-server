-- Workspace staging can belong to either task-create journal.
ALTER TABLE task_workspace_creations
    ADD COLUMN dashboard_operation_id uuid REFERENCES dashboard_graph_intents(operation_id),
    ADD CHECK (dashboard_operation_id IS NULL OR dashboard_operation_id = task_id);
ALTER TABLE task_workspace_creations
    ADD COLUMN human_operation_id uuid
        GENERATED ALWAYS AS (CASE WHEN dashboard_operation_id IS NULL THEN task_id END) STORED
        REFERENCES human_graph_operations(operation_id) ON DELETE CASCADE,
    DROP CONSTRAINT task_workspace_creations_task_id_fkey;
UPDATE meta SET value='299' WHERE key='state_format_version';
