SELECT CASE
   WHEN EXISTS(SELECT 1 FROM execution_attempts WHERE task_id=$2 AND attempt_id<>$1 AND holds_task)
     THEN 'another attempt holds the task'
   WHEN EXISTS(SELECT 1 FROM profiled_stopped_dispositions WHERE attempt_id=$1)
     THEN 'the attempt already has a disposition'
   WHEN EXISTS(SELECT 1 FROM task_holds_current WHERE task_id=$2)
     THEN 'the task has an owner hold'
   WHEN EXISTS(SELECT 1 FROM question_decisions WHERE attempt_id=$1 AND state='pending')
     OR EXISTS(SELECT 1 FROM review_subjects s JOIN human_decision_requests d USING(subject_digest)
               WHERE s.report_id=$3 AND d.state='pending')
     THEN 'an owner decision is pending'
   WHEN EXISTS(SELECT 1 FROM owner_task_retry_intents i JOIN dashboard_operations d USING(operation_id)
               WHERE i.predecessor=$1 AND i.released_at IS NULL AND d.disposition IN ('pending','unknown'))
     THEN 'an owner retry is pending'
   WHEN EXISTS(SELECT 1 FROM reviewed_revision_deliveries WHERE report_id=$3)
     OR EXISTS(SELECT 1 FROM delivery_merge_evidence WHERE result_id=$3)
     OR EXISTS(SELECT 1 FROM delivery_ancestry_receipts WHERE report_id=$3)
     THEN 'this result already has a verified delivery; settle it through that path'
   WHEN EXISTS(SELECT 1 FROM delivery_decisions WHERE result_id=$3 AND decision<>'held')
     THEN 'the result already has a delivery decision'
   WHEN EXISTS(SELECT 1 FROM profiled_auto_settlements WHERE report_id=$3
               AND (disposition<>'held' OR operation_id IS NOT NULL))
     THEN 'another settlement already owns this result'
 END
