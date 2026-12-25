-- A provider account a worker reported as limited (a typed provider-limit stop
-- on its result report). Selection sees the account's credentials as switched
-- off until `unavailable_until_ms` and offers on it again by itself after that.
-- One row per account; a later report keeps the later instant. `reset_reported`
-- says whether the provider named the reset or the recheck Setting did.
CREATE TABLE provider_account_limits(
 provider TEXT NOT NULL CHECK(octet_length(provider) BETWEEN 1 AND 512),
 account_reference TEXT NOT NULL CHECK(octet_length(account_reference) BETWEEN 1 AND 512),
 unavailable_until_ms BIGINT NOT NULL CHECK(unavailable_until_ms>0),
 reset_reported BOOLEAN NOT NULL,
 reported_at_ms BIGINT NOT NULL CHECK(reported_at_ms>0),
 attempt_id UUID NOT NULL,
 PRIMARY KEY(provider,account_reference));

-- What the worker last reported about a launch that did not start, kept beside
-- the closure (never-granted closures are immutable and carry a detail only for a
-- decline): the worker's own error for a granted launch it then closed before the
-- agent started (`POST /v2/worker/launch-failure` for a granted attempt), or, for
-- an offer or preparation window that ran out, how far the worker had come.
-- `task.work` shows it as the closure's detail in place of nothing or a fixed
-- sentence.
CREATE TABLE profiled_launch_errors(
 attempt_id UUID PRIMARY KEY REFERENCES execution_attempts(attempt_id) ON DELETE CASCADE,
 detail TEXT NOT NULL CHECK(octet_length(detail) BETWEEN 1 AND 1100),
 reported_at_ms BIGINT NOT NULL CHECK(reported_at_ms>0));

UPDATE meta SET value='368' WHERE key='state_format_version';
