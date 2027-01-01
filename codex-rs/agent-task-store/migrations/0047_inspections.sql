-- Keep one current inspection per requirement outside the bounded history.
-- Existing records retain their exact order. New observations are allocated
-- under the attempt write lock, independent of clock resolution and call IDs.
ALTER TABLE validation_calls ADD COLUMN inspection_sequence INTEGER NOT NULL DEFAULT 0;

CREATE VIEW validation_call_timeline AS
SELECT attempt_id, call_id, body_json, status,
       ROW_NUMBER() OVER (
           PARTITION BY attempt_id
           ORDER BY inspection_sequence, julianday(json_extract(recorded_at, '$')), call_id
       ) AS observation
FROM validation_calls;

CREATE VIEW superseded_inspections AS
SELECT attempt_id, call_id, observation FROM (
    SELECT attempt_id, call_id, observation,
           MAX(observation) OVER (
               PARTITION BY attempt_id, json_extract(body_json, '$.command_summary')
           ) AS latest
    FROM validation_call_timeline
    WHERE status = '"succeeded"' AND json_extract(body_json, '$.command_summary') GLOB 'inspect:*'
)
WHERE observation < latest;

-- Pruning is confined to superseded inspection records of an unsealed
-- attempt. A sealed receipt retains every proof, including older citations.
DROP TRIGGER validation_calls_delete_immutable;
CREATE TRIGGER validation_calls_delete_immutable
BEFORE DELETE ON validation_calls
WHEN NOT EXISTS (
    SELECT 1 FROM attempts
    WHERE attempt_id = OLD.attempt_id AND state = '"active"' AND sealed_at IS NULL
) OR EXISTS (
    SELECT 1 FROM receipts WHERE attempt_id = OLD.attempt_id
) OR NOT EXISTS (
    SELECT 1 FROM superseded_inspections
    WHERE attempt_id = OLD.attempt_id AND call_id = OLD.call_id
)
BEGIN
    SELECT RAISE(ABORT, 'validation calls cannot be deleted');
END;
