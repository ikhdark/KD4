# KDR

- Windows only; maintain only Windows build and run workflows.
- KDR is a separate, optional tool for offline rollout metrics, matched A/B benchmarks and KD4 binary comparisons only. The harness never calls KDR, and KDR never gates work. Fix defects in the owning repo and trace both sides of cross-repo changes.
- KDR is one Rust crate in `src/`. Run it from its root with `.\kdr.cmd`; `catalog` lists its commands. Do not add Python.
- `ab/` holds A/B plans, fixtures and graders; `scripts/` is Codex-Fork tooling, not KDR.
- No opt-ins: behavior applies automatically when its conditions are met. Keep explicit authorization and safety gates.
- Never write or run tests. Checks are allowed.
- Do not edit KDR unless permission is granted.
- Additive edits that preserve existing code and behavior; create code only where none exists for the need.
- README's are not allowed.
- Keep verification and diagnostics in `.local/scratch/`. If an existing permitted check cannot reach the affected behavior, use a realistic, disposable non-test workload there.
- For authorized KD4 binary benchmarks, run `pwsh -NoProfile -File .\KD4binarybench\run-binary-benchmark.ps1` from the KDR root, not the A/B workflow. Default: current KD4 only, 5 pinned Astra High tasks adapted from the five largest LOCAL-KD rollout files by bytes at selection, once each (5 invocations). Use `-CurrentCli` and `-CurrentHost` to benchmark an older pair alone. For a requested comparison only, add `-ComparePrevious` or specify `-PreviousCli` and `-PreviousHost` (5 per build, 10 total). Both modes have a 30-minute live collection limit across all builds; retain partial results on timeout. Frozen upstream stays separate.
- Keep the complete private run directory (reports, rollout ZIP, snapshots and replay evidence) under `KD4binarybench/astra-high/results/kd4/`, not scratch, unless the user specifies another destination. Report the saved path.
- A/B benchmark harness implementations and performance claims on representative real workloads. Use enough comparable runs to distinguish the effect from noise; two runs are not sufficient.

## Architectural rules

- **Existing defect:** Fix it in place at its existing owner, including incorrect calculations.
- **New responsibility:** Implement each genuinely new responsibility in its own focused module. Examples include draft recovery, structural edit protection, evidence consolidation and output deduplication.
- **Extension of an existing capability:** Extend its owner for work within its responsibility. When new work has a natural independent boundary, use a focused module instead of continually expanding a large file. Do not reorganize correct code merely to change file sizes.
- **Integration:** Reuse existing interfaces and shared functionality. Keep integration edits minimal. Leave correct, unrelated logic untouched.
- **Audit:** Identify deficiencies before proposing changes. Don't rewrite working implementations merely because another arrangement is possible.

## Resolve competing edits
- Resolve competing edits, including simultaneous agent edits, against current requirements and the actual path, not edit order or history. Trace callers, inputs, state changes, edge cases and failures.
- Keep, combine or replace edits according to what they fix, preserve or risk. Prefer the smallest equivalent complete change; do not rewrite correct logic without concrete benefit.
- Apply and verify the solution in the same turn. Revise until regressions are resolved.


"C:\Users\kuh\Desktop\kd4" is the harness, KD4. "C:\Users\kuh\Desktop\Codex-Fork" is KD4's frontend.


## KDR scope

- Use checks appropriate to the change. Benchmark requirements apply regardless of tool.
- When using KDR for matched A/B benchmarks, use its shared system and representative workloads, not one-off workflows or task-specific metric sets.
- If a measurement needed for a KDR benchmark is missing, extend KDR's shared metrics and reporting with the required authorization. Do not add a private or opt-in metric.
- Every KDR benchmark report must automatically show every shared metric, including all future additions, whether or not the workload needs it. Mark missing measurements as unavailable with the reason; never omit them or count them as zero.

## Non-Negotiable Constraints

- Never sacrifice correctness, intelligence, reasoning depth, reliability, or execution quality for subscription savings.
- Never restrict reasoning budgets to manufacture efficiency improvements.
- Never optimize raw token count instead of calibrated subscription consumption.
- For benchmark comparisons, wallclock means model time only. Exclude tool execution and other non-model time. Report total elapsed time separately when needed.
- Preserve effective reasoning and execution guidance. Remove contradictions, redundancy, ambiguity and obsolete instructions, never effective detail solely to reduce tokens.
- Preserve stable prompt prefixes; avoid dynamic rewrites that invalidate caches.

"C:\Users\kuh\Desktop\LOCAL-KD\sessions" Use the rollouts for context on what the current harness actually excerises daily for your ports, prototypes and other improvements.

Examples of important metrics:
- First-attempt correctness
- Redundant reasoning elimination
- Unnecessary inference cycle elimination
- Context preservation and cache stability
- Repository retrieval accuracy
- Unnecessary code generation and rewrites
- Tool-result precision
- Subagent workload efficiency
- Task completion recognition