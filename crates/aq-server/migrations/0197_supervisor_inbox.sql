-- Long-running supervisors P2: an inbox thread per supervisor beside its
-- conversation, owner-visible posts, and rolling retention instead of the
-- conversation retention CHECKs. Additive for a build without the flag: the
-- columns and tables are unused there, and the relaxed guards only allow what
-- the flag's retention does.

-- Each supervisor's inbox is its own mailbox thread. A volatile default is
-- evaluated per row, and it avoids an UPDATE that the scope guard refuses.
ALTER TABLE supervisor_conversation_ids
    ADD COLUMN inbox_id UUID NOT NULL DEFAULT gen_random_uuid() UNIQUE;

-- Retention is rolling (the newest `mail_retained_messages` per thread), so a
-- full conversation no longer refuses mail. The counters stay as statistics.
ALTER TABLE global_supervisor_conversation
    DROP CONSTRAINT IF EXISTS global_supervisor_conversation_retained_operations_check,
    DROP CONSTRAINT IF EXISTS global_supervisor_conversation_retained_bytes_check;
ALTER TABLE project_supervisor_conversations
    DROP CONSTRAINT IF EXISTS project_supervisor_conversations_retained_operations_check,
    DROP CONSTRAINT IF EXISTS project_supervisor_conversations_retained_bytes_check;

-- The retention-decrease guards keep the identity rules and drop the rule that
-- the retained counters never decrease.
CREATE OR REPLACE FUNCTION guard_global_supervisor_conversation() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
 IF TG_OP IN ('DELETE','TRUNCATE') THEN RAISE EXCEPTION 'global supervisor conversation history cannot be deleted'; END IF;
 IF ROW(NEW.singleton,NEW.conversation_id,NEW.revision) IS DISTINCT FROM ROW(OLD.singleton,OLD.conversation_id,OLD.revision) THEN
  RAISE EXCEPTION 'global supervisor conversation identity is immutable';
 END IF;
 RETURN NEW;
END $$;
CREATE OR REPLACE FUNCTION supervisor_scope_identity_guard() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
 IF TG_OP<>'UPDATE' THEN RAISE EXCEPTION 'supervisor identity/history is retained'; END IF;
 IF TG_TABLE_NAME='project_supervisor_conversations' THEN
  IF ROW(NEW.conversation_id,NEW.project_id,NEW.revision) IS DISTINCT FROM ROW(OLD.conversation_id,OLD.project_id,OLD.revision) THEN
   RAISE EXCEPTION 'supervisor identity/history is retained';
  END IF;
 ELSE RAISE EXCEPTION 'supervisor scope is immutable'; END IF;
 RETURN NEW;
END $$;

-- Original owner mail to a conversation stays immutable, except that the
-- rolling retention of the server may delete the oldest rows of a thread.
CREATE OR REPLACE FUNCTION guard_central_global_mail() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
 IF TG_OP='DELETE' AND TG_TABLE_NAME='mailbox_messages' AND current_setting('aq.supervisor_retention',true)='on' THEN
  RETURN OLD;
 END IF;
 IF TG_OP='TRUNCATE' THEN
  IF TG_TABLE_NAME='mailbox_messages' THEN
   IF EXISTS(SELECT 1 FROM mailbox_messages WHERE mailbox_key=central_global_mailbox_key() OR recipient->>'kind'='global_supervisor') THEN
    RAISE EXCEPTION 'global supervisor original mail cannot be truncated';
   END IF;
  ELSE
   IF EXISTS(SELECT 1 FROM mailbox_operations WHERE response->>'contract'='human-supervisor-conversation-1') THEN
    RAISE EXCEPTION 'global supervisor original receipts cannot be truncated';
   END IF;
  END IF;
  RETURN NULL;
 END IF;
 IF TG_TABLE_NAME='mailbox_messages' THEN
  IF OLD.mailbox_key=central_global_mailbox_key() OR OLD.recipient->>'kind'='global_supervisor'
   OR (TG_OP='UPDATE' AND (NEW.mailbox_key=central_global_mailbox_key() OR NEW.recipient->>'kind'='global_supervisor')) THEN
   RAISE EXCEPTION 'global supervisor original mail is immutable';
  END IF;
 ELSE
  IF OLD.response->>'contract'='human-supervisor-conversation-1'
   OR (TG_OP='UPDATE' AND NEW.response->>'contract'='human-supervisor-conversation-1') THEN
   RAISE EXCEPTION 'global supervisor original receipt is immutable';
  END IF;
 END IF;
 IF TG_OP='DELETE' THEN RETURN OLD; END IF;
 RETURN NEW;
END $$;

-- A supervisor acknowledges inbox mail here: mailbox_receipts belongs to
-- worker attempts. The row goes with its message.
CREATE TABLE supervisor_inbox_receipts (
    message_id UUID PRIMARY KEY REFERENCES mailbox_messages(message_id) ON DELETE CASCADE,
    disposition TEXT NOT NULL CHECK(disposition IN ('received','read')),
    acknowledged_at_ms BIGINT NOT NULL CHECK(acknowledged_at_ms > 0)
);

-- `supervisor.post`: a supervisor message in its conversation. `anchor` is the
-- newest owner cursor when it was posted (at least 1), which places it in the
-- conversation order beside the owner messages and replies.
CREATE TABLE supervisor_posts (
    message_id UUID PRIMARY KEY REFERENCES mailbox_messages(message_id) ON DELETE CASCADE,
    conversation_id UUID NOT NULL REFERENCES supervisor_conversation_ids(conversation_id),
    anchor BIGINT NOT NULL CHECK(anchor >= 1)
);
CREATE INDEX supervisor_posts_order ON supervisor_posts(conversation_id, anchor);

-- Rolling retention reads one thread newest first.
CREATE INDEX supervisor_mail_thread_age ON mailbox_messages(thread_id, created_at_ms);

UPDATE meta SET value='197' WHERE key='state_format_version';
