CREATE TABLE observation_cursor_recoveries (
 node_id UUID NOT NULL REFERENCES observation_nodes(node_id),
 operation_id UUID NOT NULL,
 actor_id UUID NOT NULL,
 recorded_at_ms BIGINT NOT NULL CHECK(recorded_at_ms>0),
 request JSONB NOT NULL,
 PRIMARY KEY(node_id,operation_id)
);
CREATE TRIGGER observation_cursor_recovery_immutable BEFORE UPDATE OR DELETE ON observation_cursor_recoveries
 FOR EACH ROW EXECUTE FUNCTION refuse_observation_history_mutation();

-- One gap per node. A new registration fences the old gap. On this boot,
-- delivery beyond the recovered baseline proves the worker can send again.
CREATE TABLE observation_cursor_gaps (
 node_id UUID PRIMARY KEY REFERENCES observation_nodes(node_id),
 boot_id UUID NOT NULL,
 worker_acknowledged_through BIGINT NOT NULL CHECK(worker_acknowledged_through>0)
);

CREATE VIEW observation_active_transports AS
 SELECT o.node_id FROM observation_transport_owners o
 JOIN nodes n ON n.id=o.node_id
 JOIN execution_nodes x ON x.node_id=o.node_id
 JOIN observation_nodes l ON l.node_id=o.node_id
 LEFT JOIN observation_cursor_gaps g ON g.node_id=o.node_id
   AND g.boot_id::text=x.state#>>'{identity,boot_id}'
 WHERE n.revoked_at IS NULL AND o.state->>'phase'='active'
   AND o.state->>'current_boot_id'=x.state#>>'{identity,boot_id}'
   AND (g.node_id IS NULL OR l.through_sequence>g.worker_acknowledged_through);

UPDATE meta SET value='285' WHERE key='state_format_version';
