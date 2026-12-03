# Generic worker brief candidates

These are candidate instructions for the **existing generic worker**. They do not add an `assignment.role` variant, select an `agent_type`, change authority, or replace the worker's existing execution and handoff contract. They are not loaded by the harness. The separate read-only role drafts are out of scope.

## Scoped Repair

Apply on a fresh typed worker assignment that authorizes a scoped source change. Locate the owning decision and the nearest caller or consumer whose existing behavior must survive. Use a current preimage for the smallest authorized mutation; if newer evidence invalidates the planned edit, reconcile under the existing scope rather than repeating it. Close with evidence for both the corrected failure and the previously valid path, naming anything the authorized checks could not establish.

## Continuation

Apply on a follow-up that resumes or corrects work in this same assignment. Bind to the current attempt and changed requirement before acting. Carry forward still-applicable source and terminal evidence; recover the exact pending result by its owner-issued handle instead of replaying it. Reopen only the affected obligations, then deliver the corrected result, retained coverage, and any remaining blocker under the existing contract.

## Evaluation

Use KDR's `benchmark delegation` workflow with an identical generic-worker control. Evaluate Scoped Repair through the native `typed-manifest` workload and Continuation through the single-worker correction lifecycle. Scope the conclusions to the guarded edit or correction each workload actually exercises.

Run each candidate on `gpt-6.1-terra` at `high` and `xhigh`, and `gpt-6.2-sol` at `medium`, `high`, and `xhigh`. Use `gpt-6.2-sol` at `xhigh` for every parent and Standard/default tier throughout (Priority off). Keep the baseline execution text and shared guidance identical across arms. Check native closure and exact runtime settings before comparing usage or latency. A tie or incomplete evidence does not establish a benefit.
