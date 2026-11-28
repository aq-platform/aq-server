-- A new immutable routing catalog exposes work.route's balancing policy.
SET LOCAL lock_timeout = '5s';
ALTER TABLE playbook_namespaces DROP CONSTRAINT playbook_namespaces_catalog_profile_check;
ALTER TABLE playbook_namespaces ADD CHECK(catalog_profile IN (1,2,3,4,5,6,7,8,9,10,11,12,13));
UPDATE meta SET value='193' WHERE key='state_format_version';
