-- Complement review_fingerprints for discarded memories in the same scope.
CREATE INDEX capture_inactive_fingerprints ON memories(project_id, content_fingerprint)
    WHERE status IN ('archived','superseded');
