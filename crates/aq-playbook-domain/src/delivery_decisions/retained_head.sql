-- The retained result head of merge evidence `m`: COALESCE(p.head,retained.head).
JOIN profiled_launches l ON l.attempt_id=m.attempt_id
JOIN profiled_result_reports r ON r.report_id=m.result_id AND r.attempt_id=m.attempt_id
LEFT JOIN delivery_pushed_results p ON p.report_id=m.result_id AND p.attempt_id=m.attempt_id
LEFT JOIN delivery_git_grants g ON g.attempt_id=m.attempt_id
-- Legacy reports retain their source through the transport owner instead of
-- a task ref. Use the report's receipt order, as native settlement does, and
-- let native settlement revalidate its complete owner acknowledgement.
LEFT JOIN LATERAL (
    SELECT t.receipt#>>'{source,hex}' AS head
    FROM jsonb_array_elements_text(COALESCE(
        convert_from(r.report_bytes,'UTF8')::jsonb->'source_receipt_ids','[]'::jsonb
    )) WITH ORDINALITY AS refs(id,position)
    JOIN source_transfers t ON t.import_operation_id::text=refs.id
    WHERE t.attempt_id=m.attempt_id AND t.state='retained' AND t.central_receipt IS NOT NULL
      AND t.repository_id::text=l.execution_spec#>>'{source,repository_id}'
    ORDER BY refs.position LIMIT 1
) retained ON p.head IS NULL
