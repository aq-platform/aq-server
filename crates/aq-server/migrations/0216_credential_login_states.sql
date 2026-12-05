-- A stored subscription login the provider refused (refresh_token_reused,
-- invalid_grant) needs the owner's current login before it can be leased
-- again. One row per lineage while that holds; any newer version appended to
-- the lineage (an operator reload or import, or a refresh) deletes it in the
-- same transaction, so a row is always current. The row names no secret.
CREATE TABLE credential_login_states (
 credential_identity text NOT NULL CHECK (length(credential_identity) BETWEEN 3 AND 1100),
 credential_revision bigint NOT NULL CHECK (credential_revision > 0),
 base_digest text NOT NULL CHECK (base_digest ~ '^[0-9a-f]{64}$'),
 state text NOT NULL CHECK (state = 'needs_reload'),
 reason text NOT NULL CHECK (reason IN ('refresh_token_reused','invalid_grant')),
 rejected_digest text CHECK (rejected_digest IS NULL OR rejected_digest ~ '^[0-9a-f]{64}$'),
 provider text NOT NULL CHECK (length(provider) BETWEEN 1 AND 512),
 account_reference text NOT NULL CHECK (length(account_reference) BETWEEN 1 AND 512),
 marked_at_ms bigint NOT NULL CHECK (marked_at_ms > 0),
 PRIMARY KEY (credential_identity, credential_revision, base_digest)
);

-- provider.credential.reload receipts: the operation ID names one reload for
-- its actor; a retry with the same content replays the response, a retry with
-- other content is a conflict. Responses carry status only.
CREATE TABLE credential_reload_operations (
 actor_id uuid NOT NULL,
 operation_id uuid NOT NULL,
 payload_digest text NOT NULL,
 http_status integer NOT NULL DEFAULT 200 CHECK (http_status BETWEEN 200 AND 599),
 response jsonb NOT NULL,
 created_at_ms bigint NOT NULL CHECK (created_at_ms > 0),
 PRIMARY KEY (actor_id, operation_id)
);

UPDATE meta SET value='216' WHERE key='state_format_version';
