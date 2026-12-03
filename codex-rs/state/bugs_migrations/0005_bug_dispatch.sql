-- Legacy reports keep no inferred local eligibility: a display cwd might be remote.
ALTER TABLE bugs ADD COLUMN git_enrichment_cwd TEXT;
ALTER TABLE bugs ADD COLUMN git_enrichment_pending INTEGER NOT NULL DEFAULT 0
    CHECK (git_enrichment_pending IN (0, 1)
           AND (git_enrichment_pending = 0 OR git_enrichment_cwd IS NOT NULL));

CREATE TRIGGER bugs_git_enrichment_cwd_immutable
BEFORE UPDATE OF git_enrichment_cwd ON bugs
BEGIN
    SELECT RAISE(ABORT, 'immutable bug Git enrichment cwd');
END;

CREATE INDEX bugs_unattempted_id ON bugs (id)
    WHERE status = 'pending' AND attempt_count = 0 AND claim_token IS NULL;
CREATE INDEX bugs_git_pending_id ON bugs (id, git_enrichment_cwd)
    WHERE git_enrichment_pending = 1;
CREATE INDEX bugs_git_pending_cwd ON bugs (git_enrichment_cwd)
    WHERE git_enrichment_pending = 1;

CREATE TABLE bug_git_claims (
    cwd TEXT PRIMARY KEY NOT NULL,
    token TEXT NOT NULL,
    claimed_at INTEGER NOT NULL
);
