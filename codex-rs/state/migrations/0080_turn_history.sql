-- A searchable index of past turns. Every row is derived from a rollout, which
-- stays the record: dropping these tables loses nothing. Rows belong to their
-- thread, so the transaction that deletes a thread deletes them too.
CREATE TABLE turn_history_sources (
    thread_id TEXT PRIMARY KEY NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    -- Version of the extraction. Another version is read again from the start.
    format INTEGER NOT NULL,
    -- Where the next pass resumes: the start of the last turn, which can still grow.
    resume_offset INTEGER NOT NULL,
    resume_line INTEGER NOT NULL,
    -- Hash of the bytes before that place, which shows that the file only grew.
    resume_sha256 TEXT NOT NULL,
    -- Size of the uncompressed rollout that was read.
    seen_bytes INTEGER NOT NULL,
    -- threads.updated_at_ms when it was read.
    thread_updated_at_ms INTEGER NOT NULL
);

CREATE TABLE turn_history (
    id INTEGER PRIMARY KEY,
    thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    turn_id TEXT NOT NULL,
    first_line INTEGER NOT NULL,
    last_line INTEGER NOT NULL,
    started_at_ms INTEGER NOT NULL,
    ended_at_ms INTEGER NOT NULL,
    -- Whether a user or an agent asked for it. A rollback counts only these turns.
    instructed INTEGER NOT NULL,
    request TEXT NOT NULL,
    -- NULL when the turn gave no final answer.
    outcome TEXT,
    edits TEXT NOT NULL,
    commands TEXT NOT NULL,
    UNIQUE (thread_id, turn_id)
);

CREATE INDEX turn_history_ended_at_idx ON turn_history(ended_at_ms DESC);

-- Finds the threads of a project without reading their long texts.
CREATE INDEX idx_threads_turn_history_scope
    ON threads(updated_at_ms DESC, cwd, git_origin_url, rollout_path, id);

-- Holds only the word index. The texts are in turn_history. A deleted row is only
-- marked here: whoever deletes a thread runs 'optimize', which removes its words.
CREATE VIRTUAL TABLE turn_history_words USING fts5(
    request, outcome, paths, commands,
    content = '', contentless_delete = 1, tokenize = 'porter unicode61'
);

CREATE TRIGGER turn_history_words_delete AFTER DELETE ON turn_history BEGIN
    DELETE FROM turn_history_words WHERE rowid = OLD.id;
END;
