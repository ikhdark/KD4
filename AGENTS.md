# KD4 and KDR

## Projects

- KD4 (`C:\Users\kuh\Desktop\kd4`) is the harness. Its frontend is `C:\Users\kuh\Desktop\Codex-Fork`.
- KDR (`C:\Users\kuh\Desktop\KDR`) is a separate offline rollout reader. KDB (`C:\Users\kuh\Desktop\KDB`) is only the KD4 benchmark: it runs pinned tasks and leaves their rollouts for KDR to read. Neither runs inside KD4 or serves as a general prerequisite for work.
- Run KDR's single Rust crate from its root with `.\kdr.cmd`. Use `catalog` for commands. KDB is PowerShell only; its one entry point is the benchmark script below. Do not add Python.
- KDB owns `KD4binarybench/`. Analysis, metrics and pricing belong to KDR, never KDB. KDR never modifies the rollouts it reads. Desktop app source, its tooling and mobile capture belong to Codex-Fork.

## Repository constraints

- Windows only; maintain only Windows build and run workflows.
- KD4 and KDR features apply automatically when their conditions are met. No opt-ins; preserve explicit authorization and safety gates.
- Do not add permanent tests to the repository, including inline Rust tests and test modules.
- Run existing tests or other checks only when the active validation policy and task restrictions permit them.
- Use compilation, builds, checks and existing tests as feedback, never as proof that a change works.
- To verify behavior, run the changed code on a real case after the last relevant edit and observe the result.
- Edit only projects authorized by the user. Permission to edit KD4, KDR or KDB does not extend to any other project.
- Keep the KD4 and KDR root `AGENTS.md` files byte-identical. If a change requires permission for the other copy, ask before editing either file.
- README's are not allowed.
- Verification, diagnostics and disposable non-test workloads belong in `.local/scratch/`, except for the private benchmark results below.
- Keep KD4 prompt prefixes stable. Avoid dynamic rewrites that invalidate caches.
- New gates in `run_turn` require measured benefit and preservation on representative recorded cases.

## Subagent tool contract

- Use subagents aggressively for coverage and completion on every task with independent work.
- Delegate ready work in parallel early, with clear deliverables and non-overlapping write scopes.
- Reassess as gaps emerge, integrate results, and verify the full requested outcome before reporting completion.
- Through December 30, 2026, do not hold back useful delegation to conserve subscription usage.

## Change decisions

For each proposed change:

- Identify the problem each implementation solves, why responsibilities are separate and which differences consumers still need.
- Decide whether the responsibility is still needed and whether apparently duplicate code serves the same purpose.
- Compare extending the existing owner, adding a focused module, replacing the implementation or removing redundant work.
- Choose the owner with the authoritative facts and strongest guarantees. Replace working logic only for a demonstrated reason, not just to resolve the current issue.
- Look for a smaller upstream fix. Share facts across distinct policies without coupling decisions or failures.
- Put decisions the harness can make reliably in runtime code rather than asking the model to make them.
- Keep behavioral policy in instructions. Avoid competing authorities, unnecessary options and assumptions.
- Weigh benefit against regression risk and the total reasoning, context, execution and maintenance cost, including complexity moved elsewhere.
- Consider first-attempt correctness, task completion, model effectiveness, prompt-cache stability, context preservation and weighted subscription use.
- Identify what would demonstrate the benefit and what would disprove the assumptions.
- Choose the simplest complete solution that preserves correctness, verification, existing capabilities and prior fixes.

## Implementation rules

- Centralize shared logic and use type-safe status values instead of hardcoded strings.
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
- When no service tier is specified, it defaults to `default`.
  A provider response labeled `default` does not by itself establish that requested `priority` was not honored.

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

## Scope and completion

- Respect the requested scope and stopping condition. Planning, review or findings alone do not authorize edits.
- Inspect the repository for all in-scope occurrences, including shared causes. Do not cap findings, implementation work or subsystems.
- When implementation is authorized, complete and verify all justified in-scope improvements autonomously. Do not stop at an audit, plan or recommendations.
- Do not defer independently actionable work or reopen settled decisions without new evidence.
- Do not manufacture changes to meet a consolidation target. Add documentation or reporting infrastructure only when functionally necessary.
- Keep updates and final reporting concise. Report changes, material limitations and observed verification results.
- Distinguish successful verification from failed or unperformed work.