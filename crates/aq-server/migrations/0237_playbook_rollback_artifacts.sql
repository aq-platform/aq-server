-- Binding rollback targets after engine artifact cleanup. The engine keeps
-- only the newest few activated artifacts of each source; the D9 ledger
-- (playbook_activations) records digests. This keeps the verified canonical
-- bytes of each artifact a binding's recorded activation stack can still
-- roll back to (and of the exact dependencies it requires), so a rollback
-- can install it again. Rows leave when no recorded stack needs them.
-- Rows are written inside the binding's ledger transaction before the
-- engine switch; namespace_id has no foreign key, because the key-share lock
-- one would take on the playbook_namespaces row blocks the owner's own
-- SELECT ... FOR UPDATE of that row during the switch.
-- Existing rows and tables are unchanged.
CREATE TABLE playbook_rollback_artifacts (
 namespace_id UUID NOT NULL,
 artifact TEXT NOT NULL CHECK(char_length(artifact) BETWEEN 1 AND 128),
 bytes BYTEA NOT NULL CHECK(octet_length(bytes) BETWEEN 1 AND 1048576),
 requires TEXT[] NOT NULL DEFAULT '{}' CHECK(cardinality(requires)<=256),
 retained_at_ms BIGINT NOT NULL CHECK(retained_at_ms>=0),
 PRIMARY KEY(namespace_id,artifact)
);
UPDATE meta SET value='237' WHERE key='state_format_version';
