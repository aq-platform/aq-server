-- Spec 0023 S3: additive only. Legacy execution scope is unchanged.
-- NULL ownership means server; a child inherits the root playbook's owner.
ALTER TABLE playbook_sources ADD COLUMN project_id UUID;
CREATE TABLE scoped_playbook_settings (
    key TEXT PRIMARY KEY,
    value JSONB NOT NULL,
    revision BIGINT NOT NULL DEFAULT 0 CHECK (revision >= 0)
);
-- global.documents.delivery revision 134, relayed by the owner on 2026-12-12.
-- These facts are inert unless scoped_playbooks is compiled in.
INSERT INTO scoped_playbook_settings(key,value,revision) VALUES
    ('project.c8fb7af5-c55b-51cb-8d44-fe9978c204f2.delivery.required_checks', '["Browser checks (Playwright + axe)", "Typecheck, unit tests and build"]'::jsonb, 1),
    ('project.c8fb7af5-c55b-51cb-8d44-fe9978c204f2.delivery.renumber_migrations', 'false'::jsonb, 1),
    ('project.f3a48e57-8d6c-589f-a9fc-bd49f1bd6ff0.delivery.required_checks', '["correctness"]'::jsonb, 1),
    ('project.f3a48e57-8d6c-589f-a9fc-bd49f1bd6ff0.delivery.renumber_migrations', 'false'::jsonb, 1),
    ('project.821397dc-1193-5c47-9877-796bd9d3d529.delivery.required_checks', '["check", "deployment"]'::jsonb, 1),
    ('project.821397dc-1193-5c47-9877-796bd9d3d529.delivery.renumber_migrations', 'false'::jsonb, 1),
    ('project.86fab20a-e2af-50e7-a17e-79e5128422fd.delivery.required_checks', '["Playbook tests"]'::jsonb, 1),
    ('project.86fab20a-e2af-50e7-a17e-79e5128422fd.delivery.renumber_migrations', 'false'::jsonb, 1),
    ('project.a22afccc-d61a-5f77-aef8-9fd73311c68a.delivery.required_checks', '["aq-updater static build (musl)", "distributed recovery failure matrix", "fmt and clippy", "no SQLite in Cargo.lock", "real daemon and standalone synthetic worker", "scoped agent contract conformance", "smoke (built images)", "tests", "tests (build archive)", "tests (doctests)", "tests (feature-on runs)", "tests (shard 1/6)", "tests (shard 2/6)", "tests (shard 3/6)", "tests (shard 4/6)", "tests (shard 5/6)", "tests (shard 6/6)", "update lifecycle suite"]'::jsonb, 1),
    ('project.a22afccc-d61a-5f77-aef8-9fd73311c68a.delivery.renumber_migrations', 'true'::jsonb, 1),
    ('project.247ad3c0-d889-5a0c-9f00-7c5e72b157af.delivery.required_checks', '["fmt, clippy and contracts", "tests", "worker installer"]'::jsonb, 1),
    ('project.247ad3c0-d889-5a0c-9f00-7c5e72b157af.delivery.renumber_migrations', 'false'::jsonb, 1),
    ('project.5087ad45-43af-43fb-b390-0a3f408dac3b.delivery.required_checks', '["build and test", "browser-smoke"]'::jsonb, 1),
    ('project.5087ad45-43af-43fb-b390-0a3f408dac3b.delivery.renumber_migrations', 'false'::jsonb, 1);
UPDATE meta SET value='277' WHERE key='state_format_version';
