jsonb_build_object(
    'has_result', EXISTS(SELECT 1 FROM profiled_result_reports r WHERE r.attempt_id=a.attempt_id),
    'retention', h.state#>>'{retention,kind}',
    'effects', h.state#>>'{effects,kind}',
    'publication_indeterminate', EXISTS(SELECT 1 FROM profiled_delivery_evidence p
        WHERE p.attempt_id=a.attempt_id AND p.state='indeterminate'),
    'node_slot_held', EXISTS(
        SELECT 1 FROM execution_attempt_slots slot JOIN node_machine_reports m USING(node_id)
        CROSS JOIN LATERAL jsonb_array_elements(COALESCE(m.report#>'{slot_availability,unavailable}','[]')) unavailable
        WHERE slot.attempt_id=a.attempt_id AND unavailable->>'slot'=slot.slot::text),
    'owner_hold', (EXISTS(SELECT 1 FROM task_holds_current t WHERE t.task_id=a.task_id)
        OR EXISTS(SELECT 1 FROM task_offer_refusals r
            WHERE r.task_id=a.task_id AND r.owner_gate_decision IS NOT NULL)),
    'owner_decision', (
        EXISTS(SELECT 1 FROM question_decisions q WHERE q.task_id=a.task_id AND q.state='pending'
            AND q.attempt_id IS NOT NULL)
        OR EXISTS(SELECT 1 FROM review_subjects r JOIN human_decision_requests d USING(subject_digest)
            WHERE r.task_id=a.task_id AND d.state='pending')
        OR EXISTS(SELECT 1 FROM owner_gate_decisions d
            JOIN task_offer_refusals refusal ON refusal.owner_gate_decision=d.id
            WHERE d.task_id=a.task_id
            AND NOT EXISTS(SELECT 1 FROM owner_gate_replies reply WHERE reply.decision_id=d.id
                AND reply.disposition IN ('released','kept')))
        OR EXISTS(SELECT 1 FROM playbook_host_operations op
            JOIN playbook_effects e USING(namespace_id,generation,intent_id)
            WHERE op.command_name='decision.request' AND op.status='running' AND e.status='accepted'
            AND e.operation_id=op.operation_id AND e.command_name=op.command_name
            AND NOT playbook_run_finished(e.namespace_id,e.generation,e.run_id)
            AND (op.subject_id=a.task_id::text OR EXISTS(
                SELECT 1 FROM profiled_result_reports r
                WHERE r.attempt_id=a.attempt_id AND op.subject_id=r.report_id::text))))
)
