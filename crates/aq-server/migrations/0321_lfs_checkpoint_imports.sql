-- Git LFS L9b: a checkpoint range staged for aq-git's verified source
-- exchange. The node uploads the frozen Git bundle before any missing-object
-- negotiation; the server verifies its size, SHA-256 and header, writes the
-- artifact manifest from its own attempt state and publishes both under
-- aq-git's `artifacts/incoming/<artifact_handle>`. One row is the stable
-- import identity of one attempt, checkpoint operation and repository: its
-- binding generation, exact range and transfer never change, and
-- `import_operation_id` is the `AQ-Operation` of every candidate exchange,
-- object upload and the push of the accepted head. The receipt is aq-git's
-- accepted import (range coverage included); only then may the grant proxy
-- push the head under this scope.
SET LOCAL lock_timeout = '5s';
CREATE TABLE lfs_checkpoint_imports (
    import_operation_id UUID PRIMARY KEY,
    attempt_id UUID NOT NULL REFERENCES execution_attempts(attempt_id),
    checkpoint_operation_id UUID NOT NULL,
    node_id UUID NOT NULL,
    repository_id UUID NOT NULL,
    binding_generation BIGINT NOT NULL CHECK (binding_generation > 0),
    base TEXT NOT NULL CHECK (base ~ '^[0-9a-f]{40}$'),
    head TEXT NOT NULL CHECK (head ~ '^[0-9a-f]{40}$' AND head <> base),
    task_ref TEXT NOT NULL,
    try_ref TEXT,
    -- The node's transfer: the bundle advertises refs/aq-git/transfers/<id>.
    transfer_id UUID NOT NULL UNIQUE,
    artifact_handle UUID NOT NULL UNIQUE,
    bundle_size BIGINT NOT NULL CHECK (bundle_size > 0),
    bundle_sha256 TEXT NOT NULL CHECK (bundle_sha256 ~ '^[0-9a-f]{64}$'),
    state TEXT NOT NULL CHECK (state IN ('staging', 'staged', 'accepted')),
    -- Every object aq-git listed as missing during the exchange.
    missing JSONB NOT NULL DEFAULT '[]',
    receipt JSONB,
    accepted_at_ms BIGINT,
    -- The incoming artifact directory was removed after acceptance or expiry.
    staging_released BOOLEAN NOT NULL DEFAULT FALSE,
    -- aq-git's transfer retention handle (the transfer ID) was released after
    -- the checkpoint's custody receipt finished and no backup referenced it.
    handle_released_at_ms BIGINT CHECK (handle_released_at_ms IS NULL OR state = 'accepted'),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (attempt_id, checkpoint_operation_id, repository_id),
    CHECK ((state = 'accepted') = (receipt IS NOT NULL AND accepted_at_ms IS NOT NULL))
);
CREATE INDEX lfs_checkpoint_imports_push ON lfs_checkpoint_imports (attempt_id, repository_id, head)
    WHERE state = 'accepted';
CREATE INDEX lfs_checkpoint_imports_staging ON lfs_checkpoint_imports (updated_at)
    WHERE NOT staging_released;
CREATE INDEX lfs_checkpoint_imports_handles ON lfs_checkpoint_imports (attempt_id, checkpoint_operation_id)
    WHERE state = 'accepted' AND handle_released_at_ms IS NULL;
UPDATE meta SET value='321' WHERE key='state_format_version';
