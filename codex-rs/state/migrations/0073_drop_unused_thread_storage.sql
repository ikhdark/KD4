-- Preserve historical values, not operational tables or indexes. Thread-owned
-- data follows deletion of its owner. An empty archive is removed on upgrade.
CREATE TABLE migration_73_data (
    source TEXT NOT NULL,
    thread_id TEXT REFERENCES threads(id) ON DELETE CASCADE,
    payload TEXT NOT NULL
);

INSERT INTO migration_73_data
SELECT 'threads', id, json_object('memory_mode', memory_mode)
FROM threads WHERE memory_mode <> 'enabled';
INSERT INTO migration_73_data
SELECT 'thread_dynamic_tools', thread_id, json_object(
    'position', position, 'name', name, 'description', description,
    'input_schema', input_schema, 'defer_loading', defer_loading, 'namespace', namespace)
FROM thread_dynamic_tools;
INSERT INTO migration_73_data
SELECT 'external_session_import_metadata_receipts', thread_id, json_object('content_sha256', content_sha256)
FROM external_session_import_metadata_receipts;
INSERT INTO migration_73_data
SELECT 'external_agent_config_imports', NULL, json_object(
    'import_id', import_id, 'completed_at_ms', completed_at_ms, 'successes', successes, 'failures', failures)
FROM external_agent_config_imports;
INSERT INTO migration_73_data
SELECT 'validation_history_aggregates', NULL, json_object(
    'scope_kind', scope_kind, 'repository_id', repository_id, 'fingerprint_id', fingerprint_id,
    'operation', operation, 'ecosystem', ecosystem, 'breadth', breadth, 'model_version', model_version,
    'key_version', key_version, 'completed_count', completed_count,
    'censored_below_count', censored_below_count, 'censored_above_count', censored_above_count,
    'duration_sum_ms', duration_sum_ms, 'duration_sum_squares_ms', duration_sum_squares_ms,
    'updated_at', updated_at)
FROM validation_history_aggregates;

DROP TABLE validation_history_aggregates;
DROP TABLE external_session_import_metadata_receipts;
DROP TABLE external_agent_config_imports;
DROP TABLE thread_dynamic_tools;
ALTER TABLE threads DROP COLUMN memory_mode;
