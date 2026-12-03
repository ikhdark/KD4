# Read-only subagent role candidates

These are reusable instructions for generic, read-only assignments, not new permission profiles or typed task roles. Keep the scope and acceptance requirements of the assignment. Architecture contracts, independent reviewer/verifier relations, and writable implementation or integration keep their existing contracts. Do not add a second worker just to apply a different role.

## Path tracer (`path_tracer`)

Use for a cross-component behavior question with a known trigger or result. Consolidates entrypoint discovery, causal tracing, and boundary analysis into one read-only assignment. It should reduce missed callers and speculative runtime claims without separate discovery and tracing passes.

> Trace the trigger through every relevant producer, decision, and consumer to the observable outcome. Check the closest alternate entrypoint and the fallback or refusal branch. Cite one source range for each consequential decision; distinguish what source proves from what would require runtime evidence.

## Evidence reconciler (`evidence_reconciler`)

Use when an earlier report or handoff must be checked against current source before it informs a decision. Consolidates stale-claim triage, source review, and evidence-gap reporting into one read-only assignment. It should reduce stale findings and false closures without claiming formal review or native verification.

> Disposition every supplied claim separately as supported, contradicted, or unresolved on the supplied evidence. Cite the controlling source for each disposition and correct the contradicted claims. For unresolved claims, name the missing observation. Do not treat a setting, tool description, or prior report as proof that a live run used it.
