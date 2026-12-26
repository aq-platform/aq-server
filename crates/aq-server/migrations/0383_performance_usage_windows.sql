-- Keep report windows independent of correction volume and avoid reading
-- observation JSON just to find the attempts with canonical evidence.
CREATE INDEX performance_usage_canonical_window
    ON observation_events(recorded_at_ms DESC, sequence DESC, event_id DESC)
    WHERE decision#>>'{supersedes,event_id}' IS NULL;
CREATE INDEX performance_usage_evidence_window
    ON observation_events(recorded_at_ms, attempt_id)
    WHERE (decision->>'kind' IN ('append','unresolved') OR record#>>'{body,kind,kind}'='gap')
      AND decision#>>'{supersedes,event_id}' IS NULL;

-- JSON null tests otherwise use the default selectivity and can turn the
-- ordered call limit into a full-window join and sort. Populate the expression
-- statistics now, including when upgrading a busy existing ledger.
CREATE STATISTICS performance_usage_canonical_statistics
    ON (decision#>>'{supersedes,event_id}') FROM observation_events;
ANALYZE observation_events;

UPDATE meta SET value='383' WHERE key='state_format_version';
