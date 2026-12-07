-- A NULL prior operation queues first publication. Each result can receive
-- one such request, sharing the same operation ID space as redispatch.
SET LOCAL lock_timeout = '5s';
ALTER TABLE retained_publication_redispatch_requests
    ALTER COLUMN publication_operation_id DROP NOT NULL;
CREATE UNIQUE INDEX retained_publication_first_request
    ON retained_publication_redispatch_requests(report_id)
    WHERE publication_operation_id IS NULL;
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='220' WHERE key='state_format_version';
