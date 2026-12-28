-- Persist independent source cursors; page before projecting/deduplicating scopes.
CREATE TABLE retention_discovery (
 source TEXT PRIMARY KEY,
 after_id UUID
);
INSERT INTO retention_discovery(source) VALUES
 ('agent_launch_bindings'), ('profiled_launches'), ('mailbox_messages');
UPDATE meta SET value='343' WHERE key='state_format_version';
