-- Catalog 2.13.0 (blocked is an answer). An attempt records the digest of its
-- task's input when it is offered (`attempt_input_revision`), and a delivery
-- hold records the digest of the facts it was held under: the driver announces
-- a held result again when its facts no longer match.
SET LOCAL lock_timeout = '5s';
ALTER TABLE profiled_launches ADD COLUMN input_revision TEXT
    CHECK (input_revision IS NULL OR octet_length(input_revision) BETWEEN 1 AND 128);
ALTER TABLE delivery_decisions ADD COLUMN facts_digest TEXT
    CHECK (facts_digest IS NULL OR octet_length(facts_digest) <= 128);
-- Holds a delivery playbook placed before 2.13.0 are looked at once more
-- under the current document: '' never equals a digest.
UPDATE delivery_decisions SET facts_digest=''
 WHERE decision='held' AND reason IN ('policy','returns_exhausted','publish_conflict',
   'pull_request_closed','not_mergeable','checks_failed','checks_timed_out','merge_conflict');
-- The hold timer is gone: a hold ends when its facts move (and on task.retry).
DROP TABLE delivery_hold_watch;
DROP TABLE task_hold_extensions;
UPDATE meta SET value='321' WHERE key='state_format_version';
