-- Rebuild under one migration transaction without disabling foreign keys.
-- Move the referencing tables as well so their existing records keep their parent.
CREATE TABLE bugs_next (
    id INTEGER PRIMARY KEY,
    raw_text TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('pending', 'classified', 'exhausted')),
    attempt_count INTEGER NOT NULL DEFAULT 0 CHECK (attempt_count BETWEEN 0 AND 3),
    claim_token TEXT,
    claim_timestamp INTEGER,
    failure_category TEXT CHECK (
        failure_category IS NULL OR failure_category IN (
            'cancelled', 'provider', 'malformed_output', 'schema', 'grounding'
        )
    ),
    thread_id TEXT NOT NULL,
    cwd TEXT,
    repository_root TEXT,
    git_commit TEXT,
    summary TEXT,
    severity TEXT CHECK (
        severity IS NULL OR severity IN ('critical', 'high', 'medium', 'low')
    ),
    failure_mechanism TEXT,
    affected_components TEXT,
    stated_cause TEXT,
    required_repair TEXT,
    classifier_provider_id TEXT,
    classifier_requested_model TEXT,
    classifier_resolved_model TEXT,
    classifier_reasoning_effort TEXT,
    classifier_schema_version TEXT,
    classifier_prompt_version TEXT,
    classified_at INTEGER,
    CHECK (status != 'classified' OR summary IS NOT NULL)
);

INSERT INTO bugs_next (id, raw_text, created_at, updated_at, status, attempt_count, claim_token, claim_timestamp, failure_category, thread_id, cwd, repository_root, git_commit, summary, severity, failure_mechanism, affected_components, stated_cause, required_repair, classifier_provider_id, classifier_requested_model, classifier_resolved_model, classifier_reasoning_effort, classifier_schema_version, classifier_prompt_version, classified_at)
SELECT id, raw_text, created_at, updated_at, status, attempt_count, claim_token, claim_timestamp, failure_category, thread_id, cwd, repository_root, git_commit, summary, severity, failure_mechanism, affected_components, stated_cause, required_repair, classifier_provider_id, classifier_requested_model, classifier_resolved_model, classifier_reasoning_effort, classifier_schema_version, classifier_prompt_version, classified_at FROM bugs;

CREATE TABLE bug_classifier_attempts_next (
    attempt_id TEXT PRIMARY KEY NOT NULL,
    bug_id INTEGER NOT NULL REFERENCES bugs_next(id),
    ordinal INTEGER NOT NULL CHECK (ordinal BETWEEN 1 AND 3),
    thread_id TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    receipt_json TEXT,
    UNIQUE (bug_id, ordinal)
);

INSERT INTO bug_classifier_attempts_next (attempt_id, bug_id, ordinal, thread_id, created_at, receipt_json)
SELECT attempt_id, bug_id, ordinal, thread_id, created_at, receipt_json FROM bug_classifier_attempts;

CREATE TABLE bug_git_enrichment_next (
    bug_id INTEGER PRIMARY KEY REFERENCES bugs_next(id),
    repository_root TEXT,
    git_commit TEXT,
    captured_at INTEGER NOT NULL
);

INSERT INTO bug_git_enrichment_next (bug_id, repository_root, git_commit, captured_at)
SELECT bug_id, repository_root, git_commit, captured_at FROM bug_git_enrichment;

DROP TABLE bug_classifier_attempts;
DROP TABLE bug_git_enrichment;
DROP TABLE bugs;
ALTER TABLE bugs_next RENAME TO bugs;
ALTER TABLE bug_classifier_attempts_next RENAME TO bug_classifier_attempts;
ALTER TABLE bug_git_enrichment_next RENAME TO bug_git_enrichment;

CREATE TRIGGER bugs_submission_immutable
BEFORE UPDATE OF raw_text, thread_id, cwd, repository_root, git_commit ON bugs
BEGIN
    SELECT RAISE(ABORT, 'immutable bug submission metadata');
END;

CREATE TRIGGER bug_git_enrichment_immutable
BEFORE UPDATE ON bug_git_enrichment
BEGIN
    SELECT RAISE(ABORT, 'immutable bug enrichment evidence');
END;

UPDATE bugs
SET status = 'exhausted', claim_token = NULL, claim_timestamp = NULL, updated_at = unixepoch()
WHERE status = 'pending' AND attempt_count = 3
  AND (claim_token IS NULL OR claim_timestamp < unixepoch() - 1800);

CREATE INDEX bugs_exhausted_lease
    ON bugs (status, attempt_count, claim_timestamp);
