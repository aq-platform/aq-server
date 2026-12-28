-- Each head an attempt pushed to its task ref through /v1/git and the
-- server's push filter accepted. A later push of the same attempt may name
-- any of them as its old head, beside the grant's lease, so a worker can push
-- each recorded commit during the attempt. Another attempt's heads are never
-- accepted: they live on its own grant row.
ALTER TABLE delivery_git_grants ADD COLUMN pushed_heads TEXT[] NOT NULL DEFAULT '{}';

UPDATE meta SET value='321' WHERE key='state_format_version';
