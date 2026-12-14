BEGIN;
-- Derived project artifacts retain the authored artifact's provenance. The
-- engine owns their lifetime and freezes them for already admitted runs.
CREATE TABLE playbook_scoped_artifacts (
    digest TEXT PRIMARY KEY,
    original_digest TEXT NOT NULL
);
UPDATE meta SET value='289' WHERE key='state_format_version';
COMMIT;
