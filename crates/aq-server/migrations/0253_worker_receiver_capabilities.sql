SET LOCAL lock_timeout = '5s';
ALTER TABLE worker_diagnostic_receivers
    ADD COLUMN receiver_id text NOT NULL DEFAULT 'legacy'
        CHECK (receiver_id IN ('legacy','hosted','local_diagnosis','unknown')),
    ADD COLUMN features text[] NOT NULL DEFAULT '{}',
    DROP CONSTRAINT worker_diagnostic_receivers_pkey,
    ADD PRIMARY KEY (node_id, receiver_id);
-- Before receiver identities, version 2 was stored only for held-slot support.
UPDATE worker_diagnostic_receivers SET features=ARRAY['held_slot_diagnosis_v1'] WHERE version=2;
ALTER TABLE worker_diagnostic_jobs ADD COLUMN receiver_id text
    CHECK (receiver_id IN ('legacy','hosted','local_diagnosis'));
UPDATE meta SET value='253' WHERE key='state_format_version';
