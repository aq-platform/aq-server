SELECT jsonb_build_object(
    'id', c.conversation_id,
    'actor_id', c.actor_id,
    'project_id', i.project_id,
    'label', COALESCE(p.label, 'Global supervisor'),
    'enabled', c.enabled,
    'revision', c.revision,
    'profile', c.profile,
    'phase', CASE
        WHEN NOT c.enabled AND (r.phase IS NULL OR r.phase = 'stopped') THEN 'stopped'
        WHEN r.heartbeat_at_ms IS NULL OR r.heartbeat_at_ms < $1 THEN 'unavailable'
        WHEN r.last_error IS NOT NULL THEN 'degraded'
        ELSE r.phase END,
    'stage', COALESCE(r.last_restart_reason, r.phase, 'Supervisor service is unavailable'),
    'observed_at_ms', r.heartbeat_at_ms,
    'generation', NULL,
    'session_id', c.session_id,
    'last_error', r.last_error,
    'running_since_ms', CASE WHEN r.phase = 'running' THEN r.started_at_ms END,
    'restarts', COALESCE(r.restarts, 0),
    'unread_count', (
        SELECT count(*)
        FROM mailbox_messages m
        WHERE m.thread_id = i.inbox_id
          AND NOT EXISTS (
              SELECT FROM supervisor_inbox_receipts receipt
              WHERE receipt.message_id = m.message_id AND receipt.disposition = 'read'
          )
    ),
    'open_findings', COALESCE((
        SELECT jsonb_array_length(d.findings)
        FROM supervisor_digests d
        WHERE d.conversation_id = c.conversation_id
        ORDER BY composed_at_ms DESC
        LIMIT 1
    ), 0),
    'last_command', (
        -- The outer row already supplies the actor. Seek the audit index
        -- directly instead of joining through the supervisor_actions view.
        SELECT jsonb_build_object('conversation_id', c.conversation_id) || to_jsonb(a)
        FROM command_audit a
        WHERE a.caller_kind = 'supervisor' AND a.caller_id = c.actor_id
        ORDER BY recorded_at_ms DESC, audit_id DESC
        LIMIT 1
    )
)
FROM supervisor_controls c
JOIN supervisor_conversation_ids i USING (conversation_id)
LEFT JOIN project_supervisor_conversations p USING (conversation_id)
LEFT JOIN supervisor_sessions r USING (conversation_id)
ORDER BY i.project_id IS NOT NULL, p.label, c.conversation_id
