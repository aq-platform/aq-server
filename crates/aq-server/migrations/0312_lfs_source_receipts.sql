-- Git LFS L9: central custody of the LFS objects a retained source needs.
-- A receipt is written only after the trusted peer verified the exact Git
-- range (or immutable inventory) and reported no missing object. Its object
-- rows are the consumers that keep shared bytes until the last one releases.
SET LOCAL lock_timeout = '5s';
CREATE TABLE lfs_source_receipts (
    receipt_id UUID PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('checkpoint', 'inventory')),
    attempt_id UUID NOT NULL REFERENCES execution_attempts(attempt_id),
    task_id UUID NOT NULL,
    repository_id UUID NOT NULL,
    binding_generation BIGINT NOT NULL CHECK (binding_generation > 0),
    -- checkpoint: the existing checkpoint operation and its candidate range.
    operation_id UUID,
    task_ref TEXT,
    base TEXT,
    head TEXT NOT NULL,
    -- The retained source transfer that staged the candidate, when the
    -- range was accepted before the task ref advanced.
    candidate_receipt_id UUID,
    -- inventory: the immutable manifest of a read-only or base source.
    manifest_sha256 TEXT,
    object_count INTEGER NOT NULL CHECK (object_count >= 0),
    object_bytes BIGINT NOT NULL CHECK (object_bytes >= 0),
    recorded_at_ms BIGINT NOT NULL,
    released_at_ms BIGINT,
    CHECK ((kind = 'checkpoint') = (operation_id IS NOT NULL AND task_ref IS NOT NULL
        AND base IS NOT NULL AND manifest_sha256 IS NULL)),
    CHECK ((kind = 'inventory') = (manifest_sha256 IS NOT NULL AND operation_id IS NULL)),
    UNIQUE (attempt_id, repository_id, operation_id),
    UNIQUE (attempt_id, repository_id, manifest_sha256)
);
CREATE INDEX lfs_source_receipts_range ON lfs_source_receipts
    (attempt_id, repository_id, binding_generation, base, head) WHERE kind = 'checkpoint';
CREATE INDEX lfs_source_receipts_task ON lfs_source_receipts (task_id) WHERE released_at_ms IS NULL;
CREATE TABLE lfs_source_objects (
    receipt_id UUID NOT NULL REFERENCES lfs_source_receipts(receipt_id),
    repository_id UUID NOT NULL,
    sha256 TEXT NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
    size BIGINT NOT NULL CHECK (size >= 0),
    PRIMARY KEY (receipt_id, sha256)
);
CREATE INDEX lfs_source_objects_digest ON lfs_source_objects (repository_id, sha256);
-- A release is recorded before the peer call and replayed with the same
-- operation until confirmed. `seq` fences receipts observed before it.
CREATE SEQUENCE lfs_object_release_seq;
CREATE TABLE lfs_object_releases (
    repository_id UUID NOT NULL,
    sha256 TEXT NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
    size BIGINT NOT NULL CHECK (size >= 0),
    binding_generation BIGINT NOT NULL CHECK (binding_generation > 0),
    operation_id UUID NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('releasing', 'released')),
    seq BIGINT NOT NULL,
    updated_at_ms BIGINT NOT NULL,
    PRIMARY KEY (repository_id, sha256)
);
CREATE INDEX lfs_object_releases_pending ON lfs_object_releases (operation_id) WHERE state = 'releasing';
UPDATE meta SET value='312' WHERE key='state_format_version';
