-- The held-delivery recheck (delivery_store::recover_held_delivery) brings a
-- held result back into delivery when its barrier cleared. When the result's
-- completion was refused (its automatic settlement is held with a reason),
-- the recheck records that reason here, and does not bring the result back
-- again while the completion is refused for the same reason: a replay that
-- ends in the same refusal would only repeat itself (live 2026-11-29, #356).
-- Additive: one nullable column, so an older server keeps running.
SET LOCAL lock_timeout = '5s';
ALTER TABLE delivery_decisions
    ADD COLUMN reannounced_refusal TEXT
        CHECK(reannounced_refusal IS NULL OR length(reannounced_refusal) BETWEEN 1 AND 64);
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='198' WHERE key='state_format_version';
