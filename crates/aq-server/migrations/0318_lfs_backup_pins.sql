-- Git LFS L9a: with the registered aq-git, a backup reference holds its own
-- retention handle on the exact revision (`repo.retain_commit`), so releasing
-- every other consumer or clearing worker caches cannot remove its bytes.
-- The source-retention sweep releases the handle once the reference ended
-- and records it here, so a restart repeats only unconfirmed releases.
-- References captured from a legacy peer have no handle.
SET LOCAL lock_timeout = '5s';
ALTER TABLE lfs_backup_references
    ADD COLUMN pin_handle UUID,
    ADD COLUMN pin_released_at_ms BIGINT,
    ADD CONSTRAINT lfs_backup_references_pin_release
        CHECK (pin_released_at_ms IS NULL OR (pin_handle IS NOT NULL AND released_at_ms IS NOT NULL));
CREATE INDEX lfs_backup_references_pins ON lfs_backup_references (receipt_id)
    WHERE pin_handle IS NOT NULL AND pin_released_at_ms IS NULL;
UPDATE meta SET value='318' WHERE key='state_format_version';
