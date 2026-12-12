-- Release evidence is registered by an owner/global supervisor, and verified
-- against the source archive before retaining computed capabilities.
CREATE TABLE observation_parser_releases (
    worker_version TEXT PRIMARY KEY,
    source_revision TEXT NOT NULL CHECK(source_revision ~ '^[0-9a-f]{40}$'),
    release JSONB NOT NULL,
    actor JSONB NOT NULL,
    reason TEXT NOT NULL,
    recorded_at_ms BIGINT NOT NULL
);
CREATE TABLE observation_parser_changes (
    sequence BIGSERIAL UNIQUE NOT NULL,
    change_id UUID PRIMARY KEY,
    actor JSONB NOT NULL,
    request_digest TEXT NOT NULL CHECK(length(request_digest)=64),
    reason TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('authorize','rollback')),
    harness TEXT NOT NULL CHECK(harness IN ('codex','claude')),
    parser JSONB NOT NULL,
    qualification JSONB,
    transcript_sha256 TEXT,
    rolls_back UUID UNIQUE REFERENCES observation_parser_changes(change_id),
    recorded_at_ms BIGINT NOT NULL,
    CHECK((kind='authorize' AND qualification IS NOT NULL AND transcript_sha256 IS NOT NULL AND rolls_back IS NULL)
       OR (kind='rollback' AND qualification IS NULL AND transcript_sha256 IS NULL AND rolls_back IS NOT NULL))
);
CREATE TRIGGER observation_parser_release_immutable BEFORE UPDATE OR DELETE ON observation_parser_releases
    FOR EACH ROW EXECUTE FUNCTION refuse_observation_history_mutation();
CREATE TRIGGER observation_parser_change_immutable BEFORE UPDATE OR DELETE ON observation_parser_changes
    FOR EACH ROW EXECUTE FUNCTION refuse_observation_history_mutation();
-- Bounded staging lets the 64 KiB AQ CLI and supervisor command channel carry
-- release archives and transcripts. Bodies are deleted on consumption or expiry.
CREATE TABLE observation_parser_upload_chunks (
    upload_id UUID NOT NULL,
    byte_offset BIGINT NOT NULL CHECK(byte_offset>=0),
    actor JSONB NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('archive','transcript')),
    bytes BYTEA NOT NULL CHECK(octet_length(bytes) BETWEEN 1 AND 24576),
    recorded_at_ms BIGINT NOT NULL,
    PRIMARY KEY(upload_id,byte_offset)
);
UPDATE meta SET value='277' WHERE key='state_format_version';
