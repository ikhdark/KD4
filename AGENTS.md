- Windows only; maintain only Windows build and run workflows.
- No opt-ins: behavior applies automatically when its conditions are met.
- Additive edits that preserve existing code and behavior; create code only where none exists for the need.
- README's are not allowed. 
- Keep verification and diagnostics in `.local/scratch/`. If an existing permitted check cannot reach the affected behavior, use a realistic, disposable non-test workload there.
- A/B benchmark harness implementations and performance claims on representative real workloads. Use enough comparable runs to distinguish the effect from noise; two runs are not sufficient.

## Resolve competing edits
- Evaluate existing and proposed edits using current requirements and the actual code path. Give neither automatic priority; do not depend on historical context.
- Trace relevant callers, inputs, state changes, edge cases, and failure paths. Determine what each fix resolves, preserves, and could break.
- Keep, replace, or combine edits according to correctness and task-relevant benefits. When results are equivalent, prefer the smallest complete change. Do not rewrite correct logic without a concrete benefit.
- Apply the chosen solution and verify the affected behavior within the same turn. If a regression appears, revise the solution and continue until resolved.
- If two agents are editing the same file, keep the best verison of the edit and move on.


"C:\Users\kuh\Desktop\Codex-Fork" is KD4's frontend.
"C:\Users\kuh\Desktop\KDR" is an optional tool for offline rollout metrics and matched A/B benchmarks only. The harness never calls KDR, and KDR never gates work.


## KDR scope

- KDR is not required for implementation, verification, or benchmarking. Use checks appropriate to the change. Benchmark requirements below apply regardless of the tool used.
- When using KDR for matched A/B benchmarks, use its shared system and representative workloads, not one-off workflows or task-specific metric sets.
- If a measurement needed for a KDR benchmark is missing, extend KDR's shared metrics and reporting with the required authorization. Do not add a private or opt-in metric.
- Every KDR benchmark report must automatically show every shared metric, including all future additions, whether or not the workload needs it. Mark missing measurements as unavailable with the reason; never omit them or count them as zero.

## Non-Negotiable Constraints

- Never sacrifice correctness, intelligence, reasoning depth, reliability, or execution quality for subscription savings.
- Never restrict reasoning budgets to manufacture efficiency improvements.
- Never optimize raw token count instead of calibrated subscription consumption.
- Preserve detailed, effective guidance and instructions that improve reasoning and execution.
- Remove contradictory, redundant, ambiguous, or obsolete instructions.
- Never trim effective instructions solely to reduce token count.
- Preserve stable prompt prefixes; avoid dynamic rewrites that invalidate caches.