-- Worker repository seeding episodes, derived from the node reports the
-- server already receives (`POST /v1/git/seeds`; the request is unchanged).
-- `seeding_started_at`: the report that first showed the repository seeding
-- (null when it was first reported already ready). `ready_at`: the report that
-- first showed it ready. Both survive report replacement; a repository the node
-- drops, or reports seeding again after ready, starts a new episode.
-- `seeding_exclusions`, `first_excluded_at`, `last_excluded_at`: the offer
-- polls that routing skipped the repository on the node during this episode
-- because it was still seeding. Rows stored before this migration have no
-- known times (null) and no counted exclusions.
ALTER TABLE node_repository_seeds
 ADD COLUMN seeding_started_at TIMESTAMPTZ,
 ADD COLUMN ready_at TIMESTAMPTZ,
 ADD COLUMN seeding_exclusions BIGINT NOT NULL DEFAULT 0 CHECK (seeding_exclusions >= 0),
 ADD COLUMN first_excluded_at TIMESTAMPTZ,
 ADD COLUMN last_excluded_at TIMESTAMPTZ;
UPDATE meta SET value='386' WHERE key='state_format_version';
