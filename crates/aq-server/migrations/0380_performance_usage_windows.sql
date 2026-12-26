-- Keep report windows independent of correction volume and avoid reading
-- observation JSON just to find the attempts with canonical evidence.
CREATE INDEX performance_usage_canonical_window
    ON observation_events(recorded_at_ms DESC, sequence DESC, event_id DESC)
    WHERE decision#>>'{supersedes,event_id}' IS NULL;
CREATE INDEX performance_usage_evidence_window
    ON observation_events(recorded_at_ms, attempt_id)
    WHERE (decision->>'kind' IN ('append','unresolved') OR record#>>'{body,kind,kind}'='gap')
      AND decision#>>'{supersedes,event_id}' IS NULL;

UPDATE meta SET value='380' WHERE key='state_format_version';
