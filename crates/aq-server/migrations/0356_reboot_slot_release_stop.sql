-- A node that rebooted under a new boot cannot still run an attempt of its
-- old boot. When the new boot's fresh slot report no longer holds the
-- attempt's slot and that slot was released (by worker.slot.release on a newer
-- boot, or by the worker's own verified held-slot stop diagnosis), AQ records
-- the stop itself as a lost-attempt release: proof kind `reboot_slot_release`,
-- reason `lost_after_reboot`, not charged to the lineage budgets. The proof
-- names the old boot, the new boot and the release. Every compute and stop
-- guard that accepts a lost-attempt release (0102, 0154, 0246) accepts it.
-- Additive: an older server never writes the new proof kind.
-- The owner's abandonment guard accepts that stop as well (below).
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

-- The owner's abandonment (0133) accepts the stop a lost-attempt release
-- records: the hot stop names `aq.lost-attempt-release/<attempt>` and its
-- digest is the release's receipt digest.
CREATE OR REPLACE FUNCTION profiled_stopped_disposition_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF TG_OP<>'INSERT' THEN RAISE EXCEPTION 'immutable stopped disposition'; END IF;
 IF current_setting('aq.stopped_disposition_owner',true) IS DISTINCT FROM '1'
 OR NOT EXISTS(SELECT 1 FROM users WHERE id=NEW.actor_id AND role='owner')
 OR NOT (EXISTS(SELECT 1 FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id)
   JOIN profiled_stopped_receipts s USING(attempt_id)
   WHERE a.attempt_id=NEW.attempt_id AND a.task_id=NEW.task_id AND a.kind='profiled_v1' AND a.holds_task
   AND h.state->>'status'='finished' AND h.state#>>'{stop,kind}'='stopped'
   AND h.state#>>'{stop,receipt,digest}'=NEW.receipt->>'stop_receipt_digest'
   AND encode(sha256(s.receipt_bytes),'hex')=NEW.receipt->>'stop_receipt_digest')
  OR EXISTS(SELECT 1 FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id)
   JOIN lost_attempt_releases l USING(attempt_id)
   WHERE a.attempt_id=NEW.attempt_id AND a.task_id=NEW.task_id AND a.kind='profiled_v1' AND a.holds_task
   AND h.state->>'status'='finished' AND h.state#>>'{stop,kind}'='stopped'
   AND h.state#>>'{stop,receipt,id}'='aq.lost-attempt-release/'||a.attempt_id::text
   AND h.state#>>'{stop,receipt,digest}'=NEW.receipt->>'stop_receipt_digest'
   AND l.receipt_digest=NEW.receipt->>'stop_receipt_digest')
  OR EXISTS(SELECT 1 FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id)
   JOIN profiled_launch_closures c USING(attempt_id)
   WHERE a.attempt_id=NEW.attempt_id AND a.task_id=NEW.task_id AND a.kind='profiled_v1' AND a.holds_task
   AND h.state->>'status'='cancelling' AND h.state->>'revoked'='true' AND h.state#>>'{stop,kind}'='unknown'
   AND c.receipt_digest=NEW.receipt->>'stop_receipt_digest'
   AND encode(sha256(c.receipt_bytes),'hex')=NEW.receipt->>'stop_receipt_digest'))
 OR EXISTS(SELECT 1 FROM profiled_settlement_evaluations WHERE attempt_id=NEW.attempt_id AND disposition='accepted')
 OR EXISTS(SELECT 1 FROM profiled_task_completions WHERE attempt_id=NEW.attempt_id)
 OR EXISTS(SELECT 1 FROM profiled_auto_settlements WHERE attempt_id=NEW.attempt_id AND disposition IN ('prepared','possible','confirmed'))
 THEN RAISE EXCEPTION 'owner disposition requires stopped unsettled held attempt' USING ERRCODE='23514'; END IF;
 RETURN NEW;
END $$;

UPDATE meta SET value='356' WHERE key='state_format_version';
