-- One definitive protected CI observation per scoped published commit.
-- Incomplete reads are retried after the recorded backoff.
CREATE TABLE supervisor_protected_ci (
 project_id uuid NOT NULL,
 repository_id uuid NOT NULL,
 binding_generation bigint NOT NULL CHECK (binding_generation > 0),
 reference text NOT NULL,
 head text NOT NULL CHECK (head ~ '^[0-9a-f]{40}$'),
 proof jsonb NOT NULL CHECK (octet_length(proof::text) <= 16384),
 retry_at_ms bigint,
 PRIMARY KEY (project_id, repository_id, binding_generation, reference, head)
);

UPDATE meta SET value='233' WHERE key='state_format_version';
