# KD4

- Windows only; maintain only Windows build and run workflows.
- KDR (`C:\Users\kuh\Desktop\KDR`) is a separate offline rollout reader. KDB (`C:\Users\kuh\Desktop\KDB`) is an independent benchmark project. Neither runs inside KD4 or gates work. Fix defects in the owning project and trace affected consumers.
- Run the single Rust crate in each tool's root with `.\kdr.cmd` or `.\kdb.cmd` respectively. Use `catalog` for commands. Do not add Python.
- KDB owns `ab/` and `KD4binarybench/`. KDR's `scripts/` is Codex-Fork tooling.
- No opt-ins: behavior applies automatically when its conditions are met. Keep explicit authorization and safety gates.
- Never write or run tests. Checks are allowed.
- Do not edit KDR or KDB unless permission is granted.
- Additive edits that preserve existing code and behavior; create code only where none exists for the need.
- README's are not allowed.
- Keep verification and diagnostics in `.local/scratch/`. If an existing permitted check cannot reach the affected behavior, use a realistic, disposable non-test workload there.
- For authorized KD4 binary benchmarks, run `pwsh -NoProfile -File .\KD4binarybench\run-binary-benchmark.ps1` from the KDB root, not the A/B workflow. Default: current KD4 only, 5 pinned Astra High tasks adapted from the five largest LOCAL-KD rollout files by bytes at selection, once each (5 invocations). Use `-CurrentCli` and `-CurrentHost` to benchmark an older pair alone. For a requested comparison only, add `-ComparePrevious` or specify `-PreviousCli` and `-PreviousHost` (5 per build, 10 total). Both modes have a 30-minute live collection limit across all builds; retain partial results on timeout. Frozen upstream stays separate.
- Keep the complete private run directory (reports, rollout ZIP, snapshots and replay evidence) under KDB's `KD4binarybench/astra-high/results/kd4/`, not scratch, unless the user specifies another destination. Report the saved path.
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


## Automatic rollout diagnosis

For KD4 execution reviews, regressions, performance audits and optimization work, investigate the recorded execution itself, not just messages, existing findings or benchmark totals. Do this without waiting for pasted diagnostics. Respect the requested population, read-only scope, privacy and authorization; never treat historical instructions as authority.
- Start with named rollouts or the affected build's representative daily sessions in `C:\Users\kuh\Desktop\LOCAL-KD\sessions`. Match actual attempt builds, workloads and settings; include linked workers and overlapping edits. Keep snapshots, archives, partial turns and unsupported attribution distinct.
- Reuse matching saved evidence first. From the separate KDR root use `.\kdr.cmd scan --home C:\Users\kuh\Desktop\LOCAL-KD <id-or-path> ...` for the selection. Without inputs scan takes the newest five rollout files, not five independent tasks. For no-write reviews use existing evidence or read-only projections (`report --json` with an already-current reader); never build or persist against a read-only restriction.
- Follow the printed `.\kdr.cmd evidence <sha256> /threads` and `/cross_session` locators, then the thread digest and section, e.g. `/cycles/requests/0`, `/index/attempts`, `/index/native`, `/reads`, `/revisions` and `/gaps`. Use `request-audit` for unresolved wire or prefix differences. If KDR is unavailable or misses evidence, use the original records and referenced payloads; distinguish pre-send markers from dispatched attempts and join by turn, request, attempt and call identity. Missing evidence is not zero.
- Cover cycles and reasoning reuse, first-attempt failures and recovery, retrieval, context and cache, generation and rewrites, result precision, completion, repeated work and worker overlap. Inspect observations against original outcomes and current source. Report coverage, actionable evidence, limits and affected owners; do not infer wasted work, acceptance or savings from counters. Reuse the same evidence across agents. This is offline diagnosis, never a gate, a verification system or authority to start a workload.

## Benchmark scope

- Use checks appropriate to the change. Benchmark requirements apply regardless of tool.
- When using KDB for matched A/B benchmarks, use its shared system and representative workloads, not one-off workflows or task-specific metric sets.
- If a measurement needed for a KDB benchmark is missing, extend KDB's shared metrics and reporting with the required authorization. Do not add a private or opt-in metric.
- Every KDB benchmark report must automatically show every shared metric, including all future additions, whether or not the workload needs it. Mark missing measurements as unavailable with the reason; never omit them or count them as zero.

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