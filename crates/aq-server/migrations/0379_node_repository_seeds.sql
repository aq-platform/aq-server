-- Worker repository seeding: the latest repository report of each node
-- (`POST /v1/git/seeds`). A report replaces the node's previous rows. Routing
-- reads `state` (a repository still seeding is not admissible on the node; a
-- ready one is preferred) and the swarm page shows state and size.
CREATE TABLE node_repository_seeds (
 node_id UUID NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
 repository_id UUID NOT NULL,
 state TEXT NOT NULL CHECK (state IN ('seeding', 'ready')),
 partial BOOLEAN NOT NULL,
 bytes BIGINT NOT NULL CHECK (bytes >= 0),
 reported_at TIMESTAMPTZ NOT NULL,
 PRIMARY KEY (node_id, repository_id)
);
CREATE INDEX node_repository_seeds_repository ON node_repository_seeds(repository_id);
UPDATE meta SET value='379' WHERE key='state_format_version';
