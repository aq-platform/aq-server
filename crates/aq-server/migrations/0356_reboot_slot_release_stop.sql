-- A node that rebooted under a new boot cannot still run an attempt of its
-- old boot. When the new boot's fresh slot report no longer holds the
-- attempt's slot and that slot was released (by worker.slot.release on a newer
-- boot, or by the worker's own verified held-slot stop diagnosis), AQ records
-- the stop itself as a lost-attempt release: proof kind `reboot_slot_release`,
-- reason `lost_after_reboot`, not charged to the lineage budgets. The proof
-- names the old boot, the new boot and the release. Every compute and stop
-- guard that accepts a lost-attempt release (0102, 0154, 0246) accepts it.
-- Additive: an older server never writes the new proof kind.
SET LOCAL lock_timeout = '5s';
ALTER TABLE lost_attempt_releases DROP CONSTRAINT lost_attempt_releases_proof_kind_check,
    DROP CONSTRAINT lost_attempt_releases_check,
    ADD CONSTRAINT lost_attempt_releases_proof_kind_check
        CHECK (proof_kind IN ('boot_changed','cgroup_teardown','node_revoked','reboot_slot_release')),
    ADD CONSTRAINT lost_attempt_releases_check CHECK (
        (proof_kind = 'boot_changed' AND reason = 'lost_after_reboot')
        OR (proof_kind = 'cgroup_teardown' AND reason = 'lost_after_crash')
        OR (proof_kind = 'node_revoked' AND reason = 'node_revoked')
        OR (proof_kind = 'reboot_slot_release' AND reason = 'lost_after_reboot'));
SET LOCAL lock_timeout TO DEFAULT;

UPDATE meta SET value='356' WHERE key='state_format_version';
