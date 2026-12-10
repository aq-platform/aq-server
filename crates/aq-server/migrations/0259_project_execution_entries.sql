CREATE TABLE project_execution_entries (
    project_id UUID PRIMARY KEY REFERENCES project_execution_bindings(project_id),
    revision BIGINT NOT NULL CHECK (revision > 0),
    entry JSONB NOT NULL CHECK (
        jsonb_typeof(entry) = 'object'
        AND entry->>'project_id' IS NOT DISTINCT FROM project_id::text
        AND octet_length(entry::text) <= 131072
    )
);

UPDATE meta SET value='259' WHERE key='state_format_version';
