-- The stall ladder's remaining limits become fields of the Setting
-- global.stall_limits, with the values they had as constants. A stored field
-- keeps its value. A row the application has not seeded yet is seeded whole.
UPDATE stall_settings
SET value = '{"evidence_window_secs": 900, "grace_secs": 300, "nudge_limit": 2,
  "nudge_backoff_secs": 300, "max_deferrals": 3, "notify_grace_secs": 600,
  "stop_confirm_secs": 300, "long_check_secs": 3600}'::jsonb || value;

UPDATE meta SET value='368' WHERE key='state_format_version';
