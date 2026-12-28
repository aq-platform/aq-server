-- Git LFS L9: backups that reference LFS custody receipts. While a live
-- reference names a receipt, its objects stay central even after the task's
-- own receipts finished and every other consumer released them. Expiry or
-- release of the final reference makes the bytes collectable again.
SET LOCAL lock_timeout = '5s';
-- An inventory receipt keeps its descriptor's size so a restore can name
-- the exact immutable manifest again.
ALTER TABLE lfs_source_receipts ADD COLUMN manifest_size BIGINT CHECK (manifest_size > 0);
CREATE TABLE lfs_backup_references (
    backup_id UUID NOT NULL,
    receipt_id UUID NOT NULL REFERENCES lfs_source_receipts(receipt_id),
    -- The owner's capture operation; a replay returns the same references.
    operation_id UUID NOT NULL,
    task_id UUID NOT NULL,
    repository_id UUID NOT NULL,
    captured_at_ms BIGINT NOT NULL,
    expires_at_ms BIGINT NOT NULL,
    released_at_ms BIGINT,
    PRIMARY KEY (backup_id, receipt_id),
    CHECK (expires_at_ms > captured_at_ms)
);
CREATE INDEX lfs_backup_references_live ON lfs_backup_references (receipt_id) WHERE released_at_ms IS NULL;
CREATE INDEX lfs_backup_references_operation ON lfs_backup_references (operation_id);
UPDATE meta SET value='317' WHERE key='state_format_version';
