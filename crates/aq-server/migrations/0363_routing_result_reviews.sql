-- Only an exact retained result can contribute a review. Keep the verdict
-- after release so the successor and placement scores can use it.
CREATE TABLE routing_result_reviews (
    report_id UUID PRIMARY KEY REFERENCES profiled_result_reports(report_id) ON DELETE CASCADE,
    verdict TEXT NOT NULL CHECK (verdict IN ('partial_result','criteria_not_met','criteria_met')),
    evidence_id UUID NOT NULL,
    recorded_at_ms BIGINT NOT NULL CHECK (recorded_at_ms > 0)
);
CREATE INDEX routing_result_reviews_window ON routing_result_reviews(recorded_at_ms);
CREATE INDEX delivery_decisions_routing_scores ON delivery_decisions(decided_at_ms)
    WHERE decision='completed';
ALTER TABLE delivery_admission_holds ADD COLUMN partial_result_id UUID;
<<<<<<<< HEAD:crates/aq-server/migrations/0351_routing_result_reviews.sql
UPDATE meta SET value='351' WHERE key='state_format_version';
========
UPDATE meta SET value='363' WHERE key='state_format_version';
>>>>>>>> refs/remotes/central/main:crates/aq-server/migrations/0363_routing_result_reviews.sql
