-- Queue purges in the same transaction as the deletion fences. Retain the
-- row until the separate log database commits and the original token is ACKed.
CREATE TABLE pending_deleted_thread_log_cleanup (
    thread_id TEXT PRIMARY KEY NOT NULL,
    deletion_token TEXT NOT NULL,
    FOREIGN KEY (thread_id) REFERENCES deleted_thread_owners(thread_id) ON DELETE CASCADE
);
