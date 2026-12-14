-- Keep historical records as data only, without the old live tables, indexes,
-- triggers or write paths. The migration owner removes an empty archive.
CREATE TABLE migration_44_data (source TEXT NOT NULL, payload TEXT NOT NULL);

INSERT INTO migration_44_data
SELECT 'isolated_handoffs', json_object(
    'assignment_id', assignment_id, 'source_workspace_id', source_workspace_id,
    'source_epoch', source_epoch, 'source_manifest_hash', source_manifest_hash,
    'covered_manifest_json', covered_manifest_json, 'state', state,
    'integrator_assignment_id', integrator_assignment_id,
    'created_at', created_at, 'integrated_at', integrated_at)
FROM isolated_handoffs;
INSERT INTO migration_44_data
SELECT 'verification_proofs', json_object(
    'target_attempt_id', target_attempt_id, 'evaluator_attempt_id', evaluator_attempt_id,
    'validation_call_ids_json', validation_call_ids_json)
FROM verification_proofs;
INSERT INTO migration_44_data
SELECT 'mutation_events', json_object(
    'event_id', event_id, 'attempt_id', attempt_id, 'path', path, 'created_at', created_at)
FROM mutation_events;
INSERT INTO migration_44_data
SELECT 'mutation_files', json_object(
    'attempt_id', attempt_id, 'assignment_id', assignment_id, 'path', path,
    'pre_write_hash', pre_write_hash, 'pre_write_existed', pre_write_existed,
    'final_hash', final_hash, 'attribution_confidence', attribution_confidence,
    'snapshot_name', snapshot_name, 'snapshot_retained', snapshot_retained,
    'first_observed_at', first_observed_at, 'finalized_at', finalized_at,
    'final_snapshot_name', final_snapshot_name, 'final_write_existed', final_write_existed,
    'start_epoch', start_epoch, 'end_epoch', end_epoch)
FROM mutation_files;
INSERT INTO migration_44_data
SELECT 'snapshot_gc_queue', json_object('snapshot_name', snapshot_name, 'queued_at', queued_at)
FROM snapshot_gc_queue;
INSERT INTO migration_44_data
SELECT 'write_claims', json_object(
    'assignment_id', assignment_id, 'attempt_id', attempt_id, 'scopes_json', scopes_json,
    'supersedes_json', supersedes_json, 'active', active, 'created_at', created_at,
    'released_at', released_at, 'superseded_by', superseded_by)
FROM write_claims;
INSERT INTO migration_44_data
SELECT 'contract_claims', json_object(
    'workspace_id', workspace_id, 'contract_name', contract_name, 'assignment_id', assignment_id,
    'attempt_id', attempt_id, 'active', active, 'created_at', created_at, 'released_at', released_at)
FROM contract_claims;
INSERT INTO migration_44_data
SELECT 'validation_singleflight', json_object(
    'workspace_id', workspace_id, 'start_epoch', start_epoch, 'fingerprint', fingerprint,
    'leader_call_id', leader_call_id, 'state', state, 'lease_expires_at', lease_expires_at,
    'updated_at', updated_at)
FROM validation_singleflight;
INSERT INTO migration_44_data
SELECT 'stale_recovery', json_object(
    'attempt_id', attempt_id, 'stale_events', stale_events, 'reconciliation_call_id', reconciliation_call_id,
    'last_reason', last_reason, 'updated_at', updated_at, 'last_stale_epoch', last_stale_epoch)
FROM stale_recovery;
INSERT INTO migration_44_data
SELECT 'workspace_events', json_object(
    'workspace_id', workspace_id, 'epoch', epoch, 'actor_id', actor_id, 'actor_kind', actor_kind,
    'attribution_confidence', attribution_confidence, 'paths_json', paths_json,
    'contracts_json', contracts_json, 'created_at', created_at)
FROM workspace_events;
INSERT INTO migration_44_data
SELECT 'workspace_paths', json_object(
    'workspace_id', workspace_id, 'path', path, 'content_hash', content_hash, 'existed', existed,
    'last_epoch', last_epoch, 'last_actor_id', last_actor_id,
    'attribution_confidence', attribution_confidence, 'observed_at', observed_at)
FROM workspace_paths;
INSERT INTO migration_44_data
SELECT 'workspace_repositories', json_object(
    'workspace_id', workspace_id, 'epoch', epoch, 'head_manifest_json', head_manifest_json,
    'head_manifest_storage_kind', head_manifest_storage_kind,
    'head_manifest_reference_hash', head_manifest_reference_hash, 'capture_generation', capture_generation)
FROM workspace_repositories
WHERE epoch <> 0 OR head_manifest_json <> '[]' OR head_manifest_storage_kind <> 'inline_v1'
   OR head_manifest_reference_hash IS NOT NULL OR capture_generation <> 0;
INSERT INTO migration_44_data
SELECT 'workspace_actors', json_object('workspace_id', workspace_id, 'actor_id', actor_id, 'strategy', strategy)
FROM workspace_actors WHERE strategy <> '"shared"';

-- Wake payloads were already moved to observations. Preserve any later rows
-- from old writers without assuming the cache is still synchronized.
INSERT INTO migration_44_data
SELECT 'wake_events', json_object(
    'root_session_id', root_session_id, 'wake_sequence', wake_sequence, 'event_id', event_id,
    'assignment_id', assignment_id, 'attempt_id', attempt_id, 'reason', reason,
    'body_json', body_json, 'created_at', created_at)
FROM wake_events;

DROP TABLE wake_events;
DROP TABLE isolated_handoffs;
DROP TABLE verification_proofs;
DROP TABLE mutation_events;
DROP TABLE mutation_files;
DROP TABLE snapshot_gc_queue;
DROP TABLE write_claims;
DROP TABLE contract_claims;
DROP TABLE validation_singleflight;
DROP TABLE stale_recovery;
DROP TABLE workspace_events;
DROP TABLE workspace_paths;
ALTER TABLE workspace_actors DROP COLUMN strategy;
ALTER TABLE workspace_repositories DROP COLUMN head_manifest_json;
ALTER TABLE workspace_repositories DROP COLUMN head_manifest_storage_kind;
ALTER TABLE workspace_repositories DROP COLUMN head_manifest_reference_hash;
ALTER TABLE workspace_repositories DROP COLUMN capture_generation;
ALTER TABLE workspace_repositories DROP COLUMN epoch;
