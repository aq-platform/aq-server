-- Spec 0022 §2: provider records (feature provider_records). One row per
-- provider account; the spec column holds what the owner supplied, and the
-- indexed columns repeat its identity. Records are never deleted: a removed
-- record is disabled, so attempts that hold its credential keep renewing.
CREATE TABLE provider_records (
    record_id uuid PRIMARY KEY,
    sequence bigint NOT NULL UNIQUE CHECK (sequence > 0),
    provider text NOT NULL CHECK (length(provider) BETWEEN 1 AND 512),
    credential_kind text NOT NULL CHECK (length(credential_kind) BETWEEN 1 AND 512),
    account_reference text NOT NULL CHECK (length(account_reference) BETWEEN 1 AND 512),
    endpoint_reference text NOT NULL CHECK (length(endpoint_reference) BETWEEN 1 AND 512),
    spec jsonb NOT NULL,
    enabled boolean NOT NULL,
    created_at_ms bigint NOT NULL CHECK (created_at_ms > 0),
    updated_at_ms bigint NOT NULL CHECK (updated_at_ms >= created_at_ms),
    UNIQUE (provider, account_reference, endpoint_reference)
);

-- Composite adapter definitions and harness qualifications generated from
-- the harness catalog. The version is derived from the bytes, so a row never
-- changes; rows stay while an attempt may still name them.
CREATE TABLE provider_generated_definitions (
    artifact_id text NOT NULL CHECK (length(artifact_id) BETWEEN 1 AND 512),
    version text NOT NULL CHECK (length(version) BETWEEN 1 AND 512),
    digest text NOT NULL CHECK (digest ~ '^[0-9a-f]{64}$'),
    body text NOT NULL CHECK (length(body) BETWEEN 1 AND 2097152),
    created_at_ms bigint NOT NULL CHECK (created_at_ms > 0),
    PRIMARY KEY (artifact_id, version)
);

-- Owner operation replay for provider.add and provider.remove.
CREATE TABLE provider_record_operations (
    actor_id uuid NOT NULL,
    operation_id uuid NOT NULL,
    payload_digest text NOT NULL,
    response jsonb NOT NULL,
    created_at_ms bigint NOT NULL CHECK (created_at_ms > 0),
    PRIMARY KEY (actor_id, operation_id)
);

-- The owner's limits (setting global.provider_limits).
CREATE TABLE provider_record_settings (
    singleton boolean PRIMARY KEY DEFAULT TRUE CHECK (singleton),
    revision bigint NOT NULL CHECK (revision > 0),
    max_records integer NOT NULL CHECK (max_records BETWEEN 1 AND 32),
    max_machines integer NOT NULL CHECK (max_machines BETWEEN 1 AND 256)
);
INSERT INTO provider_record_settings(singleton,revision,max_records,max_machines) VALUES (TRUE,1,16,64);

CREATE TABLE provider_rate_cards (
    singleton boolean PRIMARY KEY DEFAULT TRUE CHECK (singleton),
    revision bigint NOT NULL CHECK (revision > 0),
    cards jsonb NOT NULL CHECK (jsonb_typeof(cards)='array')
);

UPDATE meta SET value='274' WHERE key='state_format_version';
