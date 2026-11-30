-- Keep original requests and a terminal release receipt; return only orphaned charges.
ALTER TABLE profiled_source_exports ADD COLUMN released_at_ms BIGINT CHECK(released_at_ms>0);
ALTER TABLE profiled_source_exports ADD COLUMN release_actor TEXT CHECK(length(release_actor) BETWEEN 1 AND 128);
DO $$ DECLARE c RECORD; BEGIN
 FOR c IN SELECT conname FROM pg_constraint WHERE conrelid='profiled_source_exports'::regclass
 AND contype='c' AND (pg_get_constraintdef(oid) LIKE '%state%' OR pg_get_constraintdef(oid) LIKE '%charged_bytes%')
 LOOP EXECUTE format('ALTER TABLE profiled_source_exports DROP CONSTRAINT %I',c.conname); END LOOP;
END $$;
ALTER TABLE profiled_source_exports ADD CHECK (
 (state='pending' AND charged_bytes=reserved_bytes AND verified_bytes IS NULL AND verified_digest IS NULL AND released_at_ms IS NULL AND release_actor IS NULL)
 OR (state='verified' AND charged_bytes>0 AND charged_bytes<=reserved_bytes AND verified_bytes IS NOT NULL AND verified_digest IS NOT NULL AND released_at_ms IS NULL AND release_actor IS NULL)
 OR (state='released' AND charged_bytes=0 AND verified_bytes IS NULL AND verified_digest IS NULL AND released_at_ms IS NOT NULL AND release_actor IS NOT NULL));
-- Existing undated reservations get a bounded grace period after upgrade.
UPDATE profiled_source_exports SET created_at_ms=(extract(epoch FROM clock_timestamp())*1000)::BIGINT WHERE state='pending' AND created_at_ms IS NULL;
CREATE OR REPLACE FUNCTION profiled_source_export_guard() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE q JSONB; v JSONB; n BIGINT; pn BIGINT; total_metadata BIGINT; project_metadata BIGINT; incoming_metadata BIGINT;
BEGIN
 IF TG_OP='DELETE' THEN RAISE EXCEPTION 'source export owner cannot be deleted'; END IF;
 q:=convert_from(NEW.request_bytes,'UTF8')::JSONB;
 IF q->>'schema_version' IS DISTINCT FROM '1' OR q->>'operation_id' IS DISTINCT FROM NEW.operation_id::TEXT
    OR q->>'project_id' IS DISTINCT FROM NEW.project_id::TEXT
 THEN RAISE EXCEPTION 'source export request owner mismatch'; END IF;
 PERFORM pg_advisory_xact_lock(719247031);
 -- Release adds no metadata. In particular, an old creation timestamp must
 -- not make historical rows consume quota before we can return staging capacity.
 IF NEW.state<>'released' THEN
  incoming_metadata:=octet_length(NEW.request_bytes)+COALESCE(octet_length(NEW.verified_bytes),4194304);
  SELECT u.total_bytes,u.scope_bytes INTO total_metadata,project_metadata
  FROM sealed_history_usage('source_exports',NEW.project_id,COALESCE(NEW.created_at_ms,0),NEW.operation_id) u;
  IF total_metadata+incoming_metadata>268435456 OR project_metadata+incoming_metadata>67108864
  THEN RAISE EXCEPTION 'source export metadata quota'; END IF;
 END IF;
 IF TG_OP='INSERT' THEN
  IF NEW.state<>'pending' OR NEW.charged_bytes<>NEW.reserved_bytes THEN RAISE EXCEPTION 'source export needs prior reservation'; END IF;
  IF current_setting('transaction_isolation') NOT IN ('read committed','serializable') THEN RAISE EXCEPTION 'source export quota needs current visibility'; END IF;
  SELECT u.total_rows,u.scope_rows INTO n,pn FROM sealed_history_usage('source_exports',NEW.project_id,COALESCE(NEW.created_at_ms,0)) u;
  IF n>=4096 OR pn>=256
  THEN RAISE EXCEPTION 'source export row quota'; END IF;
 ELSE
  IF ROW(NEW.operation_id,NEW.project_id,NEW.request_bytes,NEW.request_digest,NEW.reserved_bytes)
      IS DISTINCT FROM ROW(OLD.operation_id,OLD.project_id,OLD.request_bytes,OLD.request_digest,OLD.reserved_bytes)
    OR (OLD.state IN ('verified','released') AND NEW IS DISTINCT FROM OLD)
    OR (OLD.state='pending' AND NEW.state NOT IN ('pending','verified','released'))
    OR (NEW.state='pending' AND NEW.charged_bytes<>OLD.charged_bytes)
  THEN RAISE EXCEPTION 'source export identity/completion is immutable'; END IF;
 END IF;
 IF NEW.state='released' AND (NEW.charged_bytes<>0 OR NEW.released_at_ms IS NULL OR NEW.release_actor IS NULL)
 THEN RAISE EXCEPTION 'source export release needs a durable receipt'; END IF;
 IF NEW.state<>'released' AND (NEW.released_at_ms IS NOT NULL OR NEW.release_actor IS NOT NULL)
 THEN RAISE EXCEPTION 'only released exports have release receipts'; END IF;
 IF NEW.state='verified' THEN
  v:=convert_from(NEW.verified_bytes,'UTF8')::JSONB;
  IF v->>'schema_version' IS DISTINCT FROM '1' OR v->>'request_digest' IS DISTINCT FROM NEW.request_digest
     OR v->>'export_operation_id' IS DISTINCT FROM NEW.operation_id::TEXT
     OR COALESCE((v->>'bundle_bytes')::BIGINT,0)<=0
     OR octet_length(COALESCE(v->>'manifest_json','')) NOT BETWEEN 1 AND 1048576
     OR (v->>'bundle_bytes')::BIGINT>1073741824
     OR octet_length(COALESCE((v->'export_response')::TEXT,''))>1048576
     OR octet_length(COALESCE((v->'retention_inspection')::TEXT,''))>16384
     OR COALESCE((v->>'observed_at_ms')::BIGINT,0)<=0
     OR COALESCE((v->>'expires_at_ms')::BIGINT,0)<=COALESCE((v->>'observed_at_ms')::BIGINT,0)
     OR (v->>'expires_at_ms')::BIGINT-(v->>'observed_at_ms')::BIGINT>30000
     OR (v->>'bundle_bytes')::BIGINT+octet_length(v->>'manifest_json')<>NEW.charged_bytes
     OR NEW.charged_bytes>NEW.reserved_bytes
     OR COALESCE(v->>'bundle_digest','') !~ '^[0-9a-f]{64}$'
     OR COALESCE(v->>'producer_installation_id','') !~ '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
     OR v->>'producer_installation_id'='00000000-0000-0000-0000-000000000000'
     OR v->>'manifest_digest' IS DISTINCT FROM encode(sha256(convert_to(v->>'manifest_json','UTF8')),'hex')
  THEN RAISE EXCEPTION 'source export verified fact mismatch'; END IF;
 END IF;
 RETURN NEW;
END $$;
UPDATE meta SET value='210' WHERE key='state_format_version';
