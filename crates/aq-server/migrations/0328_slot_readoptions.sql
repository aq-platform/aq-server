-- A running slot attempt whose session host survived a worker restart, and the
-- node boot that re-adopted it (/v2/worker/readopt). While the node's current
-- boot is the one named here, the attempt's old-boot session is still current
-- for graph and terminal operations, and a lost-attempt release is refused:
-- the node has reported the host alive. A later boot that does not re-adopt
-- the attempt clears both without touching this row.
CREATE TABLE slot_readoptions (
  attempt_id UUID PRIMARY KEY REFERENCES execution_attempts(attempt_id) ON DELETE CASCADE,
  node_id UUID NOT NULL,
  boot_id UUID NOT NULL,
  readopted_at_ms BIGINT NOT NULL
);

UPDATE meta SET value='328' WHERE key='state_format_version';
