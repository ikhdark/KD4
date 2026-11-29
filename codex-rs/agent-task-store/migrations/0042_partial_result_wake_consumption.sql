-- Link actionable worker publications to the observations committed with them.
-- The journal remains immutable; host checkpoints have no publication link.
CREATE TABLE partial_result_wake_publications (
    attempt_id TEXT NOT NULL,
    version INTEGER NOT NULL,
    wake_event_id TEXT NOT NULL UNIQUE REFERENCES observations(wake_event_id),
    PRIMARY KEY (attempt_id, version),
    FOREIGN KEY (attempt_id, version) REFERENCES partial_results(attempt_id, version)
);

-- Older worker publications have the exact version locator in the append
-- owner's summary. Backfill only unambiguous matches in the same attempt.
INSERT INTO partial_result_wake_publications (attempt_id, version, wake_event_id)
SELECT p.attempt_id, p.version, MIN(o.wake_event_id)
FROM partial_results p
JOIN observations o ON o.attempt_id = p.attempt_id AND o.kind = '"partial_result"'
WHERE p.version < 1000000
  AND json_extract(o.body_json, '$.summary') = printf(
    'Provisional partial result v%d; retrieve with get_agent_partial_result assignment_id=%s attempt_id=%s version=%d. This is not accepted evidence or terminal completion.',
    p.version, o.assignment_id, p.attempt_id, p.version
  )
GROUP BY p.attempt_id, p.version
HAVING COUNT(*) = 1;

-- Independent readers may consume the same publication. Only the reader whose
-- receipt matches can fold its wake; no stream watermark is advanced here.
CREATE TABLE partial_result_wake_consumptions (
    consuming_agent_path TEXT NOT NULL,
    wake_event_id TEXT NOT NULL REFERENCES partial_result_wake_publications(wake_event_id),
    PRIMARY KEY (consuming_agent_path, wake_event_id)
) WITHOUT ROWID;
