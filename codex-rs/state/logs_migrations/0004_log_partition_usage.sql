-- A partition's lifetime ID prevents an empty/recreated partition from matching
-- an in-flight retention plan. A revision fences changes within that lifetime.
CREATE TABLE log_partition_usage (
    generation INTEGER PRIMARY KEY AUTOINCREMENT,
    kind INTEGER NOT NULL,
    partition_key TEXT NOT NULL,
    row_count INTEGER NOT NULL,
    estimated_bytes INTEGER NOT NULL,
    ordinary_rows INTEGER NOT NULL,
    revision INTEGER NOT NULL DEFAULT 0,
    UNIQUE (kind, partition_key)
);

INSERT INTO log_partition_usage (kind, partition_key, row_count, estimated_bytes, ordinary_rows)
SELECT CASE WHEN thread_id IS NOT NULL THEN 0 WHEN process_uuid IS NOT NULL THEN 1 ELSE 2 END,
       COALESCE(thread_id, process_uuid, ''),
       COUNT(*), SUM(estimated_bytes), SUM(target != 'codex_core::tools::execution_phase')
FROM logs
GROUP BY 1, 2;

CREATE TRIGGER log_partition_usage_insert AFTER INSERT ON logs BEGIN
    UPDATE log_partition_usage
    SET row_count = row_count + 1,
        estimated_bytes = estimated_bytes + NEW.estimated_bytes,
        ordinary_rows = ordinary_rows + (NEW.target != 'codex_core::tools::execution_phase'),
        revision = revision + 1
    WHERE kind = CASE WHEN NEW.thread_id IS NOT NULL THEN 0 WHEN NEW.process_uuid IS NOT NULL THEN 1 ELSE 2 END
      AND partition_key = COALESCE(NEW.thread_id, NEW.process_uuid, '');

    INSERT INTO log_partition_usage (kind, partition_key, row_count, estimated_bytes, ordinary_rows)
    SELECT CASE WHEN NEW.thread_id IS NOT NULL THEN 0 WHEN NEW.process_uuid IS NOT NULL THEN 1 ELSE 2 END,
           COALESCE(NEW.thread_id, NEW.process_uuid, ''), 1, NEW.estimated_bytes,
           NEW.target != 'codex_core::tools::execution_phase'
    WHERE changes() = 0;
END;

CREATE TRIGGER log_partition_usage_delete AFTER DELETE ON logs BEGIN
    UPDATE log_partition_usage
    SET row_count = row_count - 1,
        estimated_bytes = estimated_bytes - OLD.estimated_bytes,
        ordinary_rows = ordinary_rows - (OLD.target != 'codex_core::tools::execution_phase'),
        revision = revision + 1
    WHERE kind = CASE WHEN OLD.thread_id IS NOT NULL THEN 0 WHEN OLD.process_uuid IS NOT NULL THEN 1 ELSE 2 END
      AND partition_key = COALESCE(OLD.thread_id, OLD.process_uuid, '');

    DELETE FROM log_partition_usage
    WHERE kind = CASE WHEN OLD.thread_id IS NOT NULL THEN 0 WHEN OLD.process_uuid IS NOT NULL THEN 1 ELSE 2 END
      AND partition_key = COALESCE(OLD.thread_id, OLD.process_uuid, '')
      AND row_count = 0;
END;

CREATE TRIGGER log_partition_usage_update
AFTER UPDATE OF id, ts, ts_nanos, thread_id, process_uuid, estimated_bytes, target ON logs BEGIN
    UPDATE log_partition_usage
    SET row_count = row_count - 1,
        estimated_bytes = estimated_bytes - OLD.estimated_bytes,
        ordinary_rows = ordinary_rows - (OLD.target != 'codex_core::tools::execution_phase'),
        revision = revision + 1
    WHERE kind = CASE WHEN OLD.thread_id IS NOT NULL THEN 0 WHEN OLD.process_uuid IS NOT NULL THEN 1 ELSE 2 END
      AND partition_key = COALESCE(OLD.thread_id, OLD.process_uuid, '');

    UPDATE log_partition_usage
    SET row_count = row_count + 1,
        estimated_bytes = estimated_bytes + NEW.estimated_bytes,
        ordinary_rows = ordinary_rows + (NEW.target != 'codex_core::tools::execution_phase'),
        revision = revision + 1
    WHERE kind = CASE WHEN NEW.thread_id IS NOT NULL THEN 0 WHEN NEW.process_uuid IS NOT NULL THEN 1 ELSE 2 END
      AND partition_key = COALESCE(NEW.thread_id, NEW.process_uuid, '');

    INSERT INTO log_partition_usage (kind, partition_key, row_count, estimated_bytes, ordinary_rows)
    SELECT CASE WHEN NEW.thread_id IS NOT NULL THEN 0 WHEN NEW.process_uuid IS NOT NULL THEN 1 ELSE 2 END,
           COALESCE(NEW.thread_id, NEW.process_uuid, ''), 1, NEW.estimated_bytes,
           NEW.target != 'codex_core::tools::execution_phase'
    WHERE changes() = 0;

    DELETE FROM log_partition_usage
    WHERE kind = CASE WHEN OLD.thread_id IS NOT NULL THEN 0 WHEN OLD.process_uuid IS NOT NULL THEN 1 ELSE 2 END
      AND partition_key = COALESCE(OLD.thread_id, OLD.process_uuid, '')
      AND row_count = 0;
END;
