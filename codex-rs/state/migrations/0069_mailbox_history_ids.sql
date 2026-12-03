-- Exact receiver retry fences, independent of pending turn input receipts.
CREATE TABLE mailbox_history_ids (
    thread_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    PRIMARY KEY (thread_id, message_id)
) WITHOUT ROWID;
