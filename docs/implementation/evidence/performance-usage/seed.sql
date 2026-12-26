-- Synthetic SQL load fixture. Empty disposable database only; bypasses owner
-- and foreign-key triggers, but retains table checks and real indexes.
\set ON_ERROR_STOP on
SET session_replication_role=replica;
INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state)
SELECT md5('attempt-'||i)::uuid, md5('task-'||i)::uuid, md5('node-'||(i%100))::uuid,
       md5('offer-'||i)::uuid, md5('session-'||i)::uuid, false, '{}'::jsonb
FROM generate_series(1,400000) i;
INSERT INTO observation_events(event_id,node_id,sequence,lineage_id,attempt_id,recorded_at_ms,record,decision)
SELECT md5('event-'||i)::uuid, md5('node-'||(i%100))::uuid,i,md5('task-'||(i%400000+1))::uuid,
       md5('attempt-'||(i%400000+1))::uuid,
       CASE WHEN i<=3200000 THEN 4000000000::bigint - 8*86400000::bigint - (i%28)*86400000::bigint ELSE 3900000000::bigint+i END,
       jsonb_build_object('body',jsonb_build_object('kind',jsonb_build_object('kind','usage'),
         'padding',repeat(md5(i::text),64))),
       jsonb_build_object('kind',CASE WHEN i%4<>1 THEN 'append' ELSE 'unresolved' END)
FROM generate_series(1,4000000) i;
INSERT INTO observation_call_heads(call_key,fact,owner_attempt_id,lineage_id)
SELECT md5(i::text)||md5(i::text), '{}'::jsonb,md5('attempt-'||(i%400000+1))::uuid,
       md5('task-'||(i%400000+1))::uuid
FROM generate_series(1,4000000) i WHERE i%4<>1;
INSERT INTO observation_facts(event_id,call_key,fact)
SELECT md5('event-'||i)::uuid, md5(i::text)||md5(i::text),
       jsonb_build_object('padding',repeat(md5(i::text),32))
FROM generate_series(1,4000000) i WHERE i%4<>1;
SET session_replication_role=origin;
VACUUM ANALYZE observation_events;
VACUUM ANALYZE observation_facts;
VACUUM ANALYZE observation_call_heads;
VACUUM ANALYZE execution_attempts;
SET session_replication_role=replica;
INSERT INTO observation_events(event_id,node_id,sequence,lineage_id,attempt_id,recorded_at_ms,record,decision)
SELECT md5('correction-'||sequence)::uuid, node_id, sequence+4000000,lineage_id,attempt_id,
       3950000000::bigint+sequence,record,
       jsonb_build_object('kind','append','supersedes',jsonb_build_object('event_id',event_id))
FROM observation_events
WHERE sequence<=4000000 AND sequence%10=0;
INSERT INTO observation_facts(event_id,call_key,fact)
SELECT md5('correction-'||sequence)::uuid,f.call_key,f.fact
FROM observation_facts f JOIN observation_events e USING(event_id)
WHERE sequence<=4000000 AND sequence%10=0;
SET session_replication_role=origin;
VACUUM ANALYZE observation_events;
VACUUM ANALYZE observation_facts;
\set ON_ERROR_STOP on
SET session_replication_role=replica;
INSERT INTO admission_source_observations(observation_id,project_id,source_policy_revision,observation,observed_at_ms,expires_at_ms)
SELECT md5('observation-'||i)::uuid,md5('project-'||(i%10))::uuid,1,'{}',1,2
FROM generate_series(1,400000) i;
INSERT INTO profiled_launches(attempt_id,decision_id,source_observation_id,launch_binding,launch_manifest,manifest_digest,execution_spec,execution_spec_digest,graph_task_observation,source_binding,offer_expires_at_ms)
SELECT md5('attempt-'||i)::uuid,md5('decision-'||i)::uuid,md5('observation-'||i)::uuid,
       '{"assignment_generation":1}', '{}', repeat('0',64),'{}',repeat('0',64),
       '{"native_offer":{"offered":{"clock":{"server_time_ms":1}}}}','{}',2
FROM generate_series(1,400000) i;
INSERT INTO intelligence_attempt_selections(attempt_id,selection_digest,selection)
SELECT md5('attempt-'||i)::uuid,repeat('0',64),
       '{"choice":{"model":"synthetic","harness":"synthetic"},"selected_at_ms":1}'
FROM generate_series(1,400000) i;
INSERT INTO profiled_started_receipts(attempt_id,node_id,operation_id,request_bytes,request_digest,receipt_bytes,before_record_revision)
SELECT md5('attempt-'||i)::uuid,md5('node-'||(i%100))::uuid,md5('start-'||i)::uuid,
       convert_to('{}','UTF8'),encode(sha256(convert_to('{}','UTF8')),'hex'),
       convert_to(jsonb_build_object('recorded_at_ms',CASE WHEN i<=320000 THEN 4000000000::bigint - 8*86400000::bigint - (i%28)*86400000::bigint ELSE 3900000000::bigint+i END)::text,'UTF8'),1
FROM generate_series(1,400000) i;
SET session_replication_role=origin;
VACUUM ANALYZE admission_source_observations;
VACUUM ANALYZE profiled_launches;
VACUUM ANALYZE intelligence_attempt_selections;
VACUUM ANALYZE profiled_started_receipts;
ANALYZE profiled_authority_hot;
ANALYZE observation_sources;
