-- Follow-up obligations are not ordinary assignment dispatches. Bind the
-- parent row to the originally authorized attempt and exact mailbox identity.
CREATE TABLE followup_coverage (
    root_session_id TEXT NOT NULL,
    sender_thread_id TEXT NOT NULL,
    turn_id TEXT NOT NULL,
    call_id TEXT NOT NULL,
    coverage_id TEXT NOT NULL,
    receiver_thread_id TEXT NOT NULL,
    assignment_id TEXT NOT NULL REFERENCES assignments(assignment_id),
    attempt_id TEXT NOT NULL REFERENCES attempts(attempt_id),
    message_id TEXT PRIMARY KEY NOT NULL,
    consumed_turn_id TEXT,
    reviewed INTEGER NOT NULL DEFAULT 0 CHECK (reviewed IN (0, 1)),
    UNIQUE (sender_thread_id, turn_id, call_id)
);

CREATE INDEX followup_coverage_ready
    ON followup_coverage (root_session_id, sender_thread_id, message_id)
    WHERE consumed_turn_id IS NOT NULL AND reviewed = 0;
