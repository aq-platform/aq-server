INSERT INTO node_storage_reports(subject, node_id, used_bps, report, observed_at_ms)
VALUES ($1, $2, $3, $4, $5)
ON CONFLICT (subject) DO UPDATE SET
    used_bps = excluded.used_bps,
    report = excluded.report || jsonb_strip_nulls(jsonb_build_object(
        'home_disk_free_bytes', node_storage_reports.report->'home_disk_free_bytes',
        'home_disk_observed_at_ms', node_storage_reports.report->'home_disk_observed_at_ms')),
    observed_at_ms = excluded.observed_at_ms
WHERE excluded.observed_at_ms >= node_storage_reports.observed_at_ms
  AND ((node_storage_reports.report - 'home_disk_free_bytes' - 'home_disk_observed_at_ms')
       IS DISTINCT FROM (excluded.report - 'home_disk_free_bytes' - 'home_disk_observed_at_ms')
       OR node_storage_reports.used_bps <> excluded.used_bps
       OR excluded.observed_at_ms - node_storage_reports.observed_at_ms >= $6)
