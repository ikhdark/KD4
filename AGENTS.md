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


## Mandatory Benchmark Acceptance Criteria

Every proposed optimization MUST demonstrate measurable improvement against the baseline in at least one of the following areas while never regressing the others. No exceptions.

- Prompt-cache stability and cache invalidation prevention.
- Redundant reasoning elimination without restricting reasoning depth.
- Unnecessary narration, progress commentary, and repeated explanation suppression.
- First-attempt correctness and execution efficiency.
- Unnecessary code generation, file rewrites, and repeated edit reduction.
- Context preservation and redundant reconstruction prevention.
- Repository retrieval accuracy and speculative exploration reduction.
- Related operation consolidation and redundant inference cycle reduction.
- Weighted subscription consumption per successfully completed task.

## Non-Negotiable Constraints

- Never sacrifice correctness, intelligence, reasoning depth, reliability, or execution quality for subscription savings.
- Never restrict reasoning budgets to manufacture efficiency improvements.
- Never optimize raw token count instead of calibrated subscription consumption.
- Preserve detailed, effective guidance and instructions that improve reasoning and execution.
- Remove contradictory, redundant, ambiguous, or obsolete instructions.
- Never trim effective instructions solely to reduce token count.
- Preserve stable prompt prefixes; avoid dynamic rewrites that invalidate caches.

## Benchmark Enforcement

- Declare expected improvements and measurement criteria before benchmarking.
- Compare equivalent workloads under controlled model, effort, and service-tier conditions.
- Use calibrated subscription accounting rather than API pricing.
- Verify every claimed improvement through measured evidence.
- Never conceal regressions through aggregate scores or selective reporting.
- Unchanged, unmeasured, inconclusive, or regressed required metrics constitute failure.
- Reject any change that fails any mandatory acceptance criterion. No exceptions.