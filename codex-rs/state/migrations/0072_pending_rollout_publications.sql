-- Durable witness, committed before a live writer can publish rollout bytes that
-- its indexed row does not cover yet. `generation` binds the witness to one
-- publication epoch and is never reused (AUTOINCREMENT): settlement removes
-- only the epoch it covered, so an older settlement never clears a newer
-- prefix. A free writer lease proves a witness has no owner left; `abandoned`
-- then withdraws the coverage certificate until the maintenance owner settles
-- the rollout.
CREATE TABLE pending_rollout_publications (
    generation INTEGER PRIMARY KEY AUTOINCREMENT,
    thread_id TEXT NOT NULL,
    rollout_path TEXT NOT NULL,
    abandoned INTEGER NOT NULL DEFAULT 0 CHECK (abandoned IN (0, 1))
);

CREATE INDEX idx_pending_rollout_publications_thread
    ON pending_rollout_publications(thread_id);
