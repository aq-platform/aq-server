-- Cutover requires server and supervisor images from the same build. Stop all
-- supervisors with proof and take a database backup before applying this file.
-- Keep conversation history (including reply attachments and cursor order).
-- A reply becomes a post anchored, like a new post, after the newest owner
-- message it answered: the last member of its turn's mail batch, or for a turn
-- without owner mail the newest owner message of the thread before the reply.
-- The reply message keeps its central_supervisor sender (actor_id, generation,
-- session_id) and global_supervisor_reply recipient, which the post reader
-- accepts.
ALTER TABLE supervisor_posts ADD COLUMN attachments JSONB NOT NULL DEFAULT '[]';
INSERT INTO supervisor_posts(message_id,conversation_id,anchor,attachments)
SELECT r.reply_message_id,m.thread_id,GREATEST(1,COALESCE(max(mm.cursor),
    (SELECT max(o.cursor) FROM mailbox_messages o WHERE o.thread_id=m.thread_id
     AND o.sender->>'kind'='owner' AND o.created_at_ms<=m.created_at_ms),1)),r.attachments
FROM central_supervisor_replies r
JOIN mailbox_messages m ON m.message_id=r.reply_message_id
JOIN central_supervisor_dispatches d ON d.dispatch_id=r.dispatch_id
LEFT JOIN central_supervisor_mail_members mm ON mm.reservation_id=d.reservation_id AND mm.actor_id=d.actor_id
GROUP BY r.reply_message_id,m.thread_id,m.created_at_ms,r.attachments
ON CONFLICT(message_id) DO NOTHING;

-- The journal keeps its historical supervisor principal without a generation FK.
ALTER TABLE dashboard_operations DROP CONSTRAINT dashboard_operations_supervisor_session_id_fkey;
DROP TABLE central_host_facts, central_host_launches,
    central_supervisor_replies, central_supervisor_credentials,
    central_supervisor_dispatches, central_supervisor_mail_members,
    central_supervisor_operations, central_supervisor_reservations,
    central_supervisor_actors, swarm_supervisor_admissions,
    central_session_generations, central_session_heads,
    supervisor_hold_followups, supervisor_service_reports;

DROP FUNCTION revoke_inactive_supervisor_credentials();
DROP FUNCTION guard_supervisor_swarm_admission();
DROP FUNCTION consume_central_supervisor_turn();
DROP FUNCTION central_supervisor_turn_complete(UUID);
DROP FUNCTION retain_central_supervisor_turn();
DROP FUNCTION guard_central_supervisor_credential();
DROP FUNCTION retain_central_host_fact();
DROP FUNCTION guard_central_session_head();
DROP FUNCTION guard_central_session_generation();
DROP FUNCTION check_central_reservation_consistency();
DROP FUNCTION guard_central_reservation_actor();
DROP FUNCTION guard_central_reservation_state();
DROP FUNCTION guard_central_reservation_immutable();
DROP FUNCTION central_global_mail_source_valid(UUID);
-- central_global_mailbox_key and guard_central_global_mail still protect the
-- retained mailbox tables and support rolling retention; keep those guards.
-- supervisor_hold_waits and supervisor_hold_waits_recorded feed the digest.

-- delivery_limits keeps hold_followup_interval_ms: it paces definitive
-- publication rejections.
UPDATE meta SET value='207' WHERE key='state_format_version';
