-- Last successful provider probe for each configured login lineage. This is
-- separate from rejection state, which is cleared when a newer login is stored.
CREATE TABLE credential_login_validations (
 credential_identity text PRIMARY KEY CHECK (length(credential_identity) BETWEEN 3 AND 1100),
 credential_revision bigint NOT NULL CHECK (credential_revision > 0),
 base_digest text NOT NULL CHECK (base_digest ~ '^[0-9a-f]{64}$'),
 validated_at_ms bigint NOT NULL CHECK (validated_at_ms > 0)
);

UPDATE meta SET value='253' WHERE key='state_format_version';
