# KD4 and KDR

## Projects

- KD4 (`C:\Users\kuh\Desktop\kd4`) is the harness. Its frontend is `C:\Users\kuh\Desktop\Codex-Fork`.
- KDR (`C:\Users\kuh\Desktop\KDR`) is a separate offline rollout reader. KDB (`C:\Users\kuh\Desktop\KDB`) is only the KD4 benchmark: it runs pinned tasks and leaves their rollouts for KDR to read. Neither runs inside KD4 or serves as a general prerequisite for work.
- Run KDR's single Rust crate from its root with `.\kdr.cmd`. Use `catalog` for commands. KDB is PowerShell only; its one entry point is the benchmark script below. Do not add Python.
- KDB owns `KD4binarybench/`. Analysis, metrics and pricing belong to KDR, never KDB. KDR only reads rollouts. Desktop app source, its tooling and mobile capture belong to Codex-Fork.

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

## Avoid unnecessary file churn

- Do not replace an existing implementation solely to resolve the current issue.
- Understand its purpose and the problems it already solves.
- Evaluate whether to extend the existing implementation, introduce a focused module, or replace the implementation.
- Prefer the smallest complete solution that preserves valid behavior and previous fixes.
- Replace existing logic only when there is a demonstrated reason to do so.
- Each file owns one concern, stated in its first line. Put new behavior in the file that owns it, or create a new file if none does.
- Before adding a rule or check, find where that decision is already made and change it there. Never decide the same thing in two places.
- Text the model reads (prompts, tool descriptions, guidance, notices) is a named `const` in the file that owns its topic. Use that name; never retype the text.

## Rollout and session audits

Default to direct, query-driven rollout investigation. KDR is optional when its specialized analysis adds value.
Inspect raw records to identify the schema, then adapt targeted Code Mode JavaScript, `query_structured`, `execution_evidence` or disposable Node.js queries to the findings.
Correlate requests, attempts, calls, outputs, errors and timestamps. Retrieve referenced payloads only when needed.
KD4 execution reviews, regression investigations, performance audits and optimizations require offline analysis of recorded execution.
Analyze the execution itself, not just messages, findings or benchmark totals.

- Daily sessions: `C:\Users\kuh\Desktop\LOCAL-KD\sessions`. Use named rollouts or representative sessions from the affected build. Daily workloads also inform ports, prototypes and other improvements.
- Match actual attempt builds, workloads and settings, including linked workers and overlapping edits. Separate independent tasks from rollout files, snapshots, archives and partial turns.
- Use matching saved evidence first, then original records and referenced payloads for gaps. Distinguish pre-send markers from dispatched attempts. Join by turn, request, attempt and call identity. Compare actual request payloads for unresolved wire or prefix differences.
- Relate observations to original outcomes, current source and affected consumers. Identify coverage gaps and unsupported attribution. Counters alone do not establish waste, acceptance or savings.

### When using KDR for offline diagnosis

- Unless the task is read-only or prohibits writes, run from the KDR root: `.\kdr.cmd scan --home C:\Users\kuh\Desktop\LOCAL-KD <id-or-path> ...`. By default, `scan` selects the newest five rollout files, not five independent tasks.
- For no-write audits and reviews, use matching saved KDR evidence or an already-current reader directly with `report --json --home C:\Users\kuh\Desktop\LOCAL-KD <id-or-path> ...`. Never build or persist results. Avoid `.\kdr.cmd` even for evidence lookup: it invokes Cargo. Both `scan` (including `scan --json`) and plain `report` save snapshots.
- Follow the printed `.\kdr.cmd evidence <sha256> /threads` and `/cross_session` locators, then the thread digest and section, e.g. `/cycles/requests/0`, `/index/attempts`, `/index/native`, `/reads`, `/revisions` and `/gaps`. Use `request-audit` for unresolved wire or prefix differences.

## KD4 benchmarks

- For authorized KD4 binary benchmarks, run `pwsh -NoProfile -File .\KD4binarybench\run-binary-benchmark.ps1` from the KDB root. Default: current KD4 only, 5 pinned Astra High tasks adapted from the five largest LOCAL-KD rollout files by bytes at selection, once each (5 invocations). Use `-CurrentCli` and `-CurrentHost` to benchmark an older pair alone. For a requested comparison only, add `-ComparePrevious` or specify `-PreviousCli` and `-PreviousHost` (5 per build, 10 total). Both modes have a 30-minute live collection limit across all builds; rollouts collected before a timeout or failure are kept.
- Keep the complete private run directory under KDB's `KD4binarybench/astra-high/results/kd4/`, not scratch, unless the user specifies another destination. It holds `new\` (and `old\` for a comparison), each a normal KD4 home with `sessions\` and `rollout-payloads\`, plus `run.json`. Report the saved path. Read it from the KDR root, e.g. `.\kdr.cmd sessions --home <run>\new`, and compare builds with `.\kdr.cmd compare --a <old rollouts> --b <new rollouts>`.
- Benchmark requirements apply regardless of tool.
- A/B benchmark harness implementations and performance claims against a matched baseline on representative real workloads. Use enough comparable runs to distinguish the effect from noise; two runs are not sufficient.
- Measure the affected operation directly. Benchmark wallclock means model time only. Report tool, I/O and other non-model time separately, and total elapsed time when needed.
- Compare calibrated subscription consumption per successfully completed task, including retries and worker usage. Raw token counts are not a substitute. Do not reduce reasoning budgets or sacrifice correctness, intelligence, reasoning depth, reliability, verification or execution quality for savings.
- Removing duplicate work alone does not establish net gains. Missing or unauthorized measurements leave the comparison open; they cannot support a gain claim or adoption of an unverified optimization.

REASONING AND DECISION CRITERIA

For every potential change, reason about:

- What problem each existing implementation actually solves.
- Why the current architecture and separation exist.
- Whether those original reasons remain valid.
- Whether the apparent duplication represents genuinely equivalent responsibilities.
- Whether an existing system already possesses the required information or capability.
- Which implementation has the strongest correctness guarantees and most appropriate ownership.
- Whether either implementation should survive or both should be replaced.
- Whether the responsibility needs to exist at all.
- Whether the change removes complexity or merely relocates it.
- Whether the model is being asked to reason about something the harness can determine reliably.
- Whether deterministic enforcement could eliminate behavioral instructions.
- Whether consolidation reduces unnecessary model choices and opportunities for incorrect assumptions.
- Whether the change introduces additional reasoning, context, execution or maintenance costs elsewhere.
- Whether shared implementation would create undesirable coupling or failure propagation.
- Whether distinct policies can operate on shared authoritative facts.
- Whether existing consumers depend on differences that must be preserved.
- Whether a smaller upstream correction eliminates a larger downstream implementation.
- Whether the proposed implementation creates new duplication, optionality or competing authority.
- Whether the expected benefits justify the implementation complexity and regression risk.
- Whether the change improves first-attempt correctness, task completion and model effectiveness.
- Whether the change improves prompt-cache stability, context preservation and weighted subscription efficiency.
- What observable evidence would establish that the implementation achieved its intended purpose.
- What evidence would disprove the assumptions behind the change.
- Whether the final implementation is the simplest complete solution that preserves required capabilities.

EXECUTION REQUIREMENTS

- This is an implementation task, not a recommendations exercise.
- Do not stop after auditing, planning or identifying improvements.
- Do not impose arbitrary finding, implementation or subsystem limits.
- Do not manufacture changes to satisfy an artificial consolidation target.
- Do not overengineer solutions.
- Do not weaken correctness, verification or existing capabilities to achieve simplification.
- Do not introduce additional documentation or reporting infrastructure unless functionally necessary.
- Do not defer independently actionable improvements.
- Do not repeatedly reconsider established conclusions without new evidence.
- Complete all authorized work autonomously.
- Keep progress updates and final reporting concise.
- Report implemented changes, material remaining limitations and actual verification results.
- Distinguish unperformed verification from successful verification.

Use centralized logic, type-safe status values instead of hardcoded strings.  

Completion requires repository-wide inspection and implementation of all justified improvements within scope.