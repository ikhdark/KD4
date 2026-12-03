-- Preserve receipts that cannot be normalized: callers must still detect
-- historical inconsistencies instead of "repairing" them by dropping evidence.
ALTER TABLE agent_job_report_receipts RENAME TO legacy_agent_job_report_receipts;

CREATE TABLE agent_job_report_provenance (
    job_id TEXT NOT NULL,
    item_id TEXT NOT NULL,
    attempt_count INTEGER NOT NULL CHECK (attempt_count > 0),
    thread_id TEXT NOT NULL,
    cancel_job INTEGER NOT NULL,
    cancellation_reason TEXT NOT NULL,
    reported_at INTEGER NOT NULL,
    PRIMARY KEY (job_id, item_id),
    FOREIGN KEY (job_id, item_id) REFERENCES agent_job_items(job_id, item_id) ON DELETE CASCADE
) WITHOUT ROWID;

INSERT INTO agent_job_report_provenance
SELECT r.job_id, r.item_id, r.attempt_count, r.thread_id, r.cancel_job, r.cancellation_reason, r.reported_at
FROM legacy_agent_job_report_receipts AS r
JOIN agent_job_items AS i USING (job_id, item_id)
WHERE i.status = 'completed'
  AND typeof(i.attempt_count) = 'integer' AND i.attempt_count > 0
  AND i.attempt_count = r.attempt_count
  AND typeof(i.reported_at) = 'integer' AND i.reported_at = r.reported_at
  AND i.result_json IS r.result_json
  AND CASE WHEN json_valid(i.result_json) THEN json_type(i.result_json) = 'object' ELSE 0 END;

DELETE FROM legacy_agent_job_report_receipts
WHERE (job_id, item_id) IN (SELECT job_id, item_id FROM agent_job_report_provenance);

-- Older binaries retain their original receipt read/insert contract. The
-- immutable item payload backs the same logical receipt without a second copy.
CREATE VIEW agent_job_report_receipts AS
SELECT p.job_id, p.item_id, p.attempt_count, p.thread_id, i.result_json,
       p.cancel_job, p.cancellation_reason, p.reported_at
FROM agent_job_report_provenance AS p
JOIN agent_job_items AS i USING (job_id, item_id)
UNION ALL
SELECT job_id, item_id, attempt_count, thread_id, result_json,
       cancel_job, cancellation_reason, reported_at
FROM legacy_agent_job_report_receipts;

CREATE TRIGGER agent_job_report_receipt_compat_insert
INSTEAD OF INSERT ON agent_job_report_receipts
BEGIN
    SELECT RAISE(ABORT, 'agent-job receipt payload does not match the completed item')
    WHERE NOT EXISTS (
        SELECT 1 FROM agent_job_items AS i
        WHERE i.job_id = NEW.job_id AND i.item_id = NEW.item_id
          AND i.result_json IS NEW.result_json
    );
    INSERT INTO agent_job_report_provenance
        (job_id, item_id, attempt_count, thread_id, cancel_job, cancellation_reason, reported_at)
    VALUES (NEW.job_id, NEW.item_id, NEW.attempt_count, NEW.thread_id, NEW.cancel_job,
        NEW.cancellation_reason, NEW.reported_at);
END;

CREATE TRIGGER agent_job_report_provenance_validate
BEFORE INSERT ON agent_job_report_provenance
BEGIN
    SELECT RAISE(ABORT, 'report provenance already exists for this agent-job item')
    WHERE EXISTS (
        SELECT 1 FROM legacy_agent_job_report_receipts AS r
        WHERE r.job_id = NEW.job_id AND r.item_id = NEW.item_id
    );
    SELECT RAISE(ABORT, 'agent-job receipt does not match a completed attempt')
    WHERE NOT EXISTS (
        SELECT 1 FROM agent_job_items AS i
        WHERE i.job_id = NEW.job_id AND i.item_id = NEW.item_id
          AND i.status = 'completed'
          AND i.attempt_count = NEW.attempt_count AND i.reported_at = NEW.reported_at
          AND CASE WHEN json_valid(i.result_json) THEN json_type(i.result_json) = 'object' ELSE 0 END
    );
END;

CREATE TRIGGER agent_job_report_provenance_immutable
BEFORE UPDATE ON agent_job_report_provenance
BEGIN
    SELECT RAISE(ABORT, 'accepted agent-job report provenance is immutable');
END;

CREATE TRIGGER agent_job_report_result_immutable
BEFORE UPDATE OF job_id, item_id, status, attempt_count, reported_at, result_json ON agent_job_items
WHEN EXISTS (
    SELECT 1 FROM agent_job_report_provenance AS p
    WHERE p.job_id = OLD.job_id AND p.item_id = OLD.item_id
)
AND (NEW.job_id IS NOT OLD.job_id OR NEW.item_id IS NOT OLD.item_id
     OR NEW.status IS NOT OLD.status OR NEW.attempt_count IS NOT OLD.attempt_count
     OR NEW.reported_at IS NOT OLD.reported_at OR NEW.result_json IS NOT OLD.result_json)
BEGIN
    SELECT RAISE(ABORT, 'accepted agent-job result is immutable');
END;
