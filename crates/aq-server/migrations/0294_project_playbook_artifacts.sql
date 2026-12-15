-- Derived project artifacts retain the authored artifact's provenance. The
-- engine owns their lifetime and freezes them for already admitted runs.
CREATE TABLE playbook_scoped_artifacts (
    digest TEXT PRIMARY KEY,
    original_digest TEXT NOT NULL
);
-- A changed assignment leaves already admitted runs on their original grant.
-- Source deletion can still revoke all of its project grants.
CREATE TABLE playbook_project_grants (
    grant_id UUID PRIMARY KEY REFERENCES playbook_grants(grant_id) ON DELETE CASCADE,
    source_id TEXT NOT NULL
);
CREATE INDEX playbook_project_grants_source ON playbook_project_grants(source_id);
UPDATE meta SET value='294' WHERE key='state_format_version';
