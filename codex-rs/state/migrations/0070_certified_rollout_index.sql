-- Older certificates did not cover indexed names or rollout provenance.
ALTER TABLE threads ADD COLUMN forked_from_id TEXT;
ALTER TABLE threads ADD COLUMN rollout_parent_thread_id TEXT;
ALTER TABLE threads ADD COLUMN legacy_name TEXT;
ALTER TABLE backfill_state ADD COLUMN rollout_root TEXT;

UPDATE backfill_state
SET status = 'pending', last_watermark = NULL, last_success_at = NULL,
    updated_at = 0, claim_token = NULL
WHERE id = 1;

-- A completed certificate is unusable while a filesystem rename is unsettled.
CREATE TABLE pending_indexed_rollout_moves (
    thread_id TEXT PRIMARY KEY NOT NULL,
    source_path TEXT NOT NULL,
    destination_path TEXT NOT NULL,
    archive INTEGER NOT NULL CHECK (archive IN (0, 1))
);
