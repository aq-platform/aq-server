-- Result media root fingerprint v2 drops st_dev. Docker Desktop reattaches its
-- virtual disk as a different block device after a host restart, so a v1
-- fingerprint (which hashed st_dev) stopped the server although the root, its
-- owner.lock marker and the storage id were unchanged. The server rebinds a v1
-- row to v2 once, only after reproducing the v1 value from the live root, so the
-- guard now admits an update that changes root_fingerprint alone. The storage id
-- and the row itself stay immutable.
CREATE OR REPLACE FUNCTION guard_result_media_storage() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
 IF TG_OP='UPDATE' AND (NEW.singleton,NEW.storage_id,NEW.created_at_ms)=(OLD.singleton,OLD.storage_id,OLD.created_at_ms) THEN
  RETURN NEW;
 END IF;
 RAISE EXCEPTION 'result media storage identity is immutable';
END $$;
UPDATE meta SET value='193' WHERE key='state_format_version';
