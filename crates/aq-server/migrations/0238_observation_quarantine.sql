-- Observation quarantine. A batch record whose source the server cannot
-- admit when the batch arrives (no enrollment row for the node, or a released
-- source whose final drain is over) is refused as an unknown source, and its
-- receipt still acknowledges the whole sequence range, so the worker deletes
-- its copy. From this migration on, ingest keeps each such record here, byte
-- for byte, in the transaction that writes the receipt: the receipt never
-- acknowledges a record whose only copy would be the worker's. The quarantine
-- admits nothing. An operator recovery (`aq-server observation-recover`)
-- admits a quarantined record into the ledger only when its source is
-- authenticated from durable server evidence (the stored enrollment, or the
-- trusted catalog's derivation for the record's own attempt and generation)
-- and the record passes the checks ingest applies to an enrolled source; it
-- records each admission below. Both tables are append-only. Additive: an
-- older server never reads or writes them.
SET LOCAL lock_timeout = '5s';
CREATE TABLE observation_quarantine (
 node_id UUID NOT NULL REFERENCES observation_nodes(node_id),
 sequence BIGINT NOT NULL CHECK(sequence > 0),
 event_id UUID NOT NULL,
 message_id UUID NOT NULL,
 source_id UUID NOT NULL,
 generation BIGINT NOT NULL CHECK(generation > 0),
 -- The record's claim; not a foreign key, because it is not yet authenticated.
 attempt_id UUID NOT NULL,
 class TEXT NOT NULL CHECK(class IN ('missing_enrollment','expired_drain')),
 record JSONB NOT NULL CHECK(octet_length(record::text) <= 98304),
 quarantined_at_ms BIGINT NOT NULL CHECK(quarantined_at_ms > 0),
 PRIMARY KEY(node_id, sequence)
);
CREATE INDEX observation_quarantine_source ON observation_quarantine(node_id, source_id, generation);
CREATE TRIGGER observation_quarantine_immutable BEFORE UPDATE OR DELETE ON observation_quarantine
 FOR EACH ROW EXECUTE FUNCTION refuse_observation_history_mutation();
-- One row per quarantined record a recovery admitted into the ledger, with the
-- evidence that authenticated its source. A catalog derivation keeps the
-- derived authority, which has no enrollment row.
CREATE TABLE observation_quarantine_recoveries (
 node_id UUID NOT NULL,
 sequence BIGINT NOT NULL,
 event_id UUID NOT NULL,
 operation_id UUID NOT NULL,
 evidence TEXT NOT NULL CHECK(evidence IN ('enrolled_authority','catalog_derivation')),
 authority JSONB CHECK(authority IS NULL OR octet_length(authority::text) <= 65536),
 authority_digest TEXT NOT NULL CHECK(length(authority_digest) = 64),
 recovered_at_ms BIGINT NOT NULL CHECK(recovered_at_ms > 0),
 PRIMARY KEY(node_id, sequence),
 FOREIGN KEY(node_id, sequence) REFERENCES observation_quarantine(node_id, sequence),
 CHECK((evidence = 'catalog_derivation') = (authority IS NOT NULL))
);
CREATE TRIGGER observation_quarantine_recovery_immutable BEFORE UPDATE OR DELETE ON observation_quarantine_recoveries
 FOR EACH ROW EXECUTE FUNCTION refuse_observation_history_mutation();
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='238' WHERE key='state_format_version';
