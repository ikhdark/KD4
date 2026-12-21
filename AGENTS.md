# KD4 and KDR

## Projects

- KD4 (`C:\Users\kuh\Desktop\kd4`) is the harness. Its frontend is `C:\Users\kuh\Desktop\Codex-Fork`.
- KDR (`C:\Users\kuh\Desktop\KDR`) is a separate offline rollout reader. KDB (`C:\Users\kuh\Desktop\KDB`) is an independent benchmark project. Neither runs inside KD4 or gates work.
- Run the single Rust crate in each tool's root with `.\kdr.cmd` or `.\kdb.cmd` respectively. Use `catalog` for commands. Do not add Python.
- KDB owns `ab/` and `KD4binarybench/`. KDR's `scripts/` is Codex-Fork tooling.

## Repository constraints

- Windows only; maintain only Windows build and run workflows.
- KD4 and KDR features apply automatically when their conditions are met. No opt-ins; preserve explicit authorization and safety gates.
- Never write or run tests. Checks are allowed.
- Edit only projects authorized by the user. Permission to edit KD4, KDR or KDB does not extend to any other project.
- Keep the KD4 and KDR root `AGENTS.md` files byte-identical. If a change requires permission for the other copy, ask before editing either file.
- README's are not allowed.
- Verification, diagnostics and disposable non-test workloads belong in `.local/scratch/`, except for the private benchmark results below.
- Keep KD4 prompt prefixes stable. Avoid dynamic rewrites that invalidate caches.
- New gates in `run_turn` require measured benefit and preservation on representative recorded cases.

## KD4 rollout diagnosis

KD4 execution reviews, regressions, performance audits and optimizations include offline analysis of the recorded execution, not just messages, findings or benchmark totals. This is not a verification gate or authorization to launch a workload.

- Daily sessions: `C:\Users\kuh\Desktop\LOCAL-KD\sessions`. Use named rollouts or representative sessions from the affected build. Daily workloads also inform ports, prototypes and other improvements.
- Match actual attempt builds, workloads and settings, including linked workers and overlapping edits. Separate independent tasks from rollout files, snapshots, archives and partial turns.
- Use matching saved evidence first, then original records and referenced payloads for gaps. Distinguish pre-send markers from dispatched attempts. Join by turn, request, attempt and call identity. Compare actual request payloads for unresolved wire or prefix differences.
- Coverage: first-attempt correctness and recovery, reasoning reuse, unnecessary inference cycles, context and cache stability, repository retrieval, code generation and rewrites, tool-result precision, task completion, repeated work and worker overlap.
- Relate observations to original outcomes, current source and affected consumers. Identify coverage gaps and unsupported attribution. Counters alone do not establish waste, acceptance or savings.

### Using KDR for offline diagnosis

- When using KDR and writes are authorized, run from the KDR root: `.\kdr.cmd scan --home C:\Users\kuh\Desktop\LOCAL-KD <id-or-path> ...`. By default, `scan` selects the newest five rollout files, not five independent tasks.
- For no-write reviews, use existing evidence or an already-current reader directly with `report --json --home C:\Users\kuh\Desktop\LOCAL-KD <id-or-path> ...`. Never build or persist results. Avoid `.\kdr.cmd` even for evidence lookup: it invokes Cargo. Both `scan` (including `scan --json`) and plain `report` save snapshots.
- Follow the printed `.\kdr.cmd evidence <sha256> /threads` and `/cross_session` locators, then the thread digest and section, e.g. `/cycles/requests/0`, `/index/attempts`, `/index/native`, `/reads`, `/revisions` and `/gaps`. Use `request-audit` for unresolved wire or prefix differences.

## KD4 benchmarks

- For authorized KD4 binary benchmarks, run `pwsh -NoProfile -File .\KD4binarybench\run-binary-benchmark.ps1` from the KDB root, not the A/B workflow. Default: current KD4 only, 5 pinned Astra High tasks adapted from the five largest LOCAL-KD rollout files by bytes at selection, once each (5 invocations). Use `-CurrentCli` and `-CurrentHost` to benchmark an older pair alone. For a requested comparison only, add `-ComparePrevious` or specify `-PreviousCli` and `-PreviousHost` (5 per build, 10 total). Both modes have a 30-minute live collection limit across all builds; retain partial results on timeout. Frozen upstream stays separate.
- Keep the complete private run directory (reports, rollout ZIP, snapshots and replay evidence) under KDB's `KD4binarybench/astra-high/results/kd4/`, not scratch, unless the user specifies another destination. Report the saved path.
- KDR is not required for implementation, verification or benchmarking. Benchmark requirements apply regardless of tool.
- A/B benchmark harness implementations and performance claims against a matched baseline on representative real workloads. Use enough comparable runs to distinguish the effect from noise; two runs are not sufficient.
- Measure the affected operation directly. Benchmark wallclock means model time only. Report tool, I/O and other non-model time separately, and total elapsed time when needed.
- Compare calibrated subscription consumption per successfully completed task, including retries and worker usage. Raw token counts are not a substitute. Do not reduce reasoning budgets or sacrifice correctness, intelligence, reasoning depth, reliability, verification or execution quality for savings.
- Removing duplicate work alone does not establish net gains. Missing or unauthorized measurements leave the comparison open; they cannot support a gain claim or adoption of an unverified optimization.

### KDB reporting

- When using KDB for matched A/B benchmarks, use its shared system and representative workloads, not one-off workflows or task-specific metric sets.
- If a measurement needed for a KDB benchmark is missing, extend KDB's shared metrics and reporting with the required authorization. Do not add a private or opt-in metric.
- Every KDB benchmark report must automatically show every shared metric, including all future additions, whether or not the workload needs it. Mark missing measurements as unavailable with the reason; never omit them or count them as zero.