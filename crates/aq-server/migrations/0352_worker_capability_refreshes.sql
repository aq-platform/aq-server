-- worker.capabilities.refresh receipts: the audit record of one owner or
-- global supervisor request for a fresh capability inventory of a worker
-- node on its current boot. The operation ID names the request; a retry with
-- the same content replays the response, other content is a conflict.
-- Refusals (offline node, boot mismatch, full observation quota, no new
-- inventory) are recorded too.
CREATE TABLE worker_capability_refreshes (
 operation_id uuid PRIMARY KEY,
 actor_id uuid NOT NULL,
 caller_kind text NOT NULL CHECK (caller_kind IN ('owner','global_supervisor')),
 node_id uuid NOT NULL,
 boot_id uuid,
 reason text NOT NULL CHECK (length(reason) BETWEEN 1 AND 2048),
 payload_digest text NOT NULL,
 outcome text NOT NULL CHECK (outcome IN ('refreshed','refused')),
 reason_code text,
 previous_inventory_revision bigint,
 inventory_revision bigint,
 http_status integer NOT NULL CHECK (http_status BETWEEN 200 AND 599),
 response jsonb NOT NULL CHECK (octet_length(response::text) <= 8192),
 requested_at_ms bigint NOT NULL CHECK (requested_at_ms > 0),
 completed_at_ms bigint NOT NULL CHECK (completed_at_ms >= requested_at_ms),
 CHECK ((outcome='refreshed') = (reason_code IS NULL)),
 CHECK (outcome<>'refreshed' OR (inventory_revision IS NOT NULL
   AND inventory_revision > COALESCE(previous_inventory_revision, 0)))
);
CREATE INDEX worker_capability_refreshes_node ON worker_capability_refreshes(node_id, requested_at_ms);

UPDATE meta SET value='352' WHERE key='state_format_version';
