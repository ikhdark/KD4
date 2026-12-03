-- Previous reports keep no inferred classifier ownership or route.
ALTER TABLE bugs ADD COLUMN classifier_owner TEXT;
ALTER TABLE bugs ADD COLUMN classifier_route_id TEXT
    CHECK ((classifier_owner IS NULL) = (classifier_route_id IS NULL));

CREATE TRIGGER bugs_classifier_route_immutable
BEFORE UPDATE OF classifier_owner, classifier_route_id ON bugs
BEGIN
    SELECT RAISE(ABORT, 'immutable bug classifier ownership and route');
END;

-- A still-running old worker issues unscoped UPDATEs with a plain UUID
-- lease. It must not take a newly scoped row even before restarting.
CREATE TRIGGER bugs_classifier_lease_owner
BEFORE UPDATE OF claim_token ON bugs
WHEN NEW.classifier_owner IS NOT NULL AND NEW.claim_token IS NOT NULL
     AND substr(NEW.claim_token, 1, length(NEW.classifier_owner) + 1) != NEW.classifier_owner || ':'
BEGIN
    SELECT RAISE(ABORT, 'bug classifier lease requires its accepting owner');
END;

CREATE INDEX bugs_classifier_unattempted_owner
    ON bugs (classifier_owner, id)
    WHERE status = 'pending' AND attempt_count = 0 AND claim_token IS NULL
      AND classifier_route_id IS NOT NULL;

CREATE INDEX bugs_classifier_pending_route
    ON bugs (classifier_owner, classifier_route_id)
    WHERE status = 'pending' AND classifier_route_id IS NOT NULL;
