-- Rolling receipts of applied settings commands. The role store writes its
-- mutation and this receipt in the same transaction.
CREATE TABLE settings_journal (
    entry_id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    recorded_at_ms bigint NOT NULL,
    caller_kind text NOT NULL CHECK (caller_kind IN ('owner', 'supervisor')),
    caller_id uuid NOT NULL,
    on_behalf_of uuid,
    project_id uuid,
    key text NOT NULL,
    unit text NOT NULL,
    operation_id uuid NOT NULL UNIQUE,
    reason text CHECK (octet_length(reason) <= 1024),
    previous_revision text NOT NULL,
    revision text NOT NULL,
    changed_fields text[] NOT NULL,
    value_digest text NOT NULL,
    value jsonb,
    request_digest text NOT NULL,
    digest text
);

UPDATE meta SET value='238' WHERE key='state_format_version';
