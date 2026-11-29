# Coordinate scoped agent work

KD4 applies the native safeguards and optimizations below once a request
supplies eligible typed inputs; choosing work, recipients, and review scope
still belongs to the coordinator. Delegate only when authorized. Keep the
root's task and evidence obligations separate from worker status. These
workflows do not add a background scheduler or transfer authority.

## Parent coverage

With KD4 runtime enabled in execution mode, native spawn and follow-up
attempts and CSV jobs register a parent plan inventory row before dispatch. The
`coverage_id` on an ordinary tracked dispatch identifies that row; a failed
dispatch can leave the same kind of row open. The parent request and any
previously recorded scope stay with the parent, including work not assigned
to any child.

Admission, waiting, partial reports, terminal worker receipts, and
cancellation never resolve the row. Use `update_plan.inventory.dispositions` in the
parent's plan to account for that work, not `resolve`. Unverified or blocked dispositions
remain open. The ordinary completion gate reads this inventory from the same
durable plan snapshot as other outstanding requirements; a checklist status
alone cannot close it. The direct, explicitly standalone CSV delivery path
can settle only its own row, after every row has reported successfully and
the final durable export has a digest. It omits `coverage_id` from the final
export receipt and cannot settle other obligations.

## Use one ownership view

Give each assignment a stable task name and an explicit read/write scope.
For distinct unresolved claims, scope each assignment to the evidence it
owns rather than asking workers to repeat the whole investigation. Group
complementary questions when the same inspection can answer them. A concise
investigation can omit work outside its agreed scope; an exhaustive request
must account for every required claim and preserve any independent checks.
KD4 registers admitted assignments and current attempt bindings automatically.
Keep the original spawn outcomes, including refusals and uncertain calls.
When reconciling several admitted assignments, fetch one compact
`agents.agent_team` list rather than reopening every known attempt:

```js
const list = await resolve_tool("agents.agent_team")({
  operation: "list", arguments: {compact: true}
});
text(list.typed_tasks.map(({task_name, assignment_id, attempt_id, workspace_id}) =>
  ({task_name, assignment_id, attempt_id, workspace_id})));
```

Join the view to the exact assignment and attempt IDs, then retrieve a single
task's full scope or receipt if that decision needs it. Missing bindings and
unresolved descendants are not successful admissions. Do not replay a
partially accepted spawn to reconstruct the view.

## Reconcile exact findings; keep detail recoverable

Have workers publish scoped findings with source identities, hashes, exact
locations, and limitations. After collecting immutable report references
(`assignment_id`, `attempt_id`, `version`), group them in one cell:

```js
const task = resolve_tool("agents.agent_task");
const refs = load("findingReportRefs"); // exact, nonempty selections
const packet = await task({operation: "group_findings", arguments: {results: refs}});
if (packet.acceptance !== "not_evaluated" || packet.discards_reports !== false)
  throw Error("Unexpected grouping receipt");
store("groupedFindingReports", packet);
text({
  reports: packet.reports.map(({assignment_id, attempt_id, version, result}) =>
    ({assignment_id, attempt_id, version, summary: result.summary, limitations: result.limitations})),
  groups: packet.groups,
  separate_verification: packet.verification_candidates
});
```

Use one current evidence check for an exact group when its members depend on
the same source observation. Keep original report IDs and counts; do not
combine conflicts, changed sources, or noncurrent attempt authority into a
verified finding. Grouping does not alter receipts or accept work. When more
detail is needed, read the exact reference with
`agents.agent_task({operation:"partial_result", arguments:ref})` and check its
assignment, attempt, and version. Project the decision and evidence locators
after inspecting the detail in the cell. When code mode prints an unchanged
native grouping result, KD4 replaces large, byte-identical repeated evidence
with an `evidence_same_as` JSON pointer to its first inline copy. Distinct,
short, edited, and ineligible data remains inline. JavaScript receives the full
result, and exact partial-result lookup remains available for each report.

## Route evidence and progress separately

Send identical evidence only to the explicit recipients who need it. Include
the actionable discovery, its source or exact recovery reference, and the
constraint it changes; do not forward the sender's history. Before sending a
reference, make sure the recipient can read it. For worker-to-root evidence,
use a typed partial result or the normal completion receipt; this workflow
does not grant ancestor messaging.

```js
const send = resolve_tool("agents.send_message");
const delivery = await send({targets: load("evidenceRecipients"), message: load("evidenceNote")});
text({status: delivery.status, accepted: delivery.accepted_targets, failed: delivery.failed_targets});
```

For a downstream task that does not require independent acquisition, reuse
an established fact from the exact sealed attempt if its source still
applies, and pass the fact with its receipt identity. If the source or
authority cannot be established, acquire it normally. Never substitute a
shared fact for evidence the recipient must acquire independently.

Queue acceptance is not consumption and does not start a turn. Reconcile
partial outcomes per recipient; do not resend to accepted targets. If the
work requires a new turn, use an explicitly authorized follow-up.

For an exact, committed `apply_patch` receipt from a typed bound writer, KD4
can queue an advisory (`kdr_at14_settled_source_change`: source path, new
SHA-256, operation ID, writer assignment and attempt) to an active sibling
in the same repository and workspace. A change needs a new SHA-256 and a path
matching the writer's write scope and the reader's read scope. Delivery is not
a substitute for refreshing relied-on source before writing. It starts no turn, grants no
scope and is not a lock: a copy you already read is stale, so re-read the path
before relying on it. Unknown, unchanged, failed, inexact, unbound,
out-of-scope and other-workspace writes publish nothing. Delivery is best effort.

KD4 automatically coalesces safe queued revisions when the producer identifies
progress that is useful and entirely replaceable. Send `progress:
{task_id, attempt_id, revision}` with stable task and attempt IDs and
monotonically increasing revisions. A new attempt has its own ID. Leave off
this metadata for findings, blockers, errors, decisions, handoffs, and any
transition a receiver must see. Keep ordinary messages as ordering barriers.
This compacts queued progress only; it cannot retract consumed messages.
After a confirmed no-effect refusal of optional progress metadata, send the
still-relevant information as ordinary mail if it is otherwise authorized.
Do not replay a message whose admission is partial or uncertain.

## Send only changed provisional statuses

For a workflow whose parent and worker already share a fixed status map,
publish the full baseline as version 1. On the next report of the **same
attempt**, put the JSON-encoded `{base:1,set:{...},remove:[...]}` in the
version-2 report's `evidence` field. An unchanged report uses empty `set` and
`remove`. For a full report instead, put the complete map in that field. This
recipe is for `F00`–`F99` statuses (`pass`, `fail`, or `unknown`); it is not a
replacement for detailed findings, source references, or terminal receipts.
Host periodic rows (see "Recover progress from a cut-off worker") are
numbered apart from a worker's own, so the baseline is version 1 and the delta
version 2 whenever the worker publishes them.

The parent retrieves both exact versions with `agents.agent_task`
(`operation:"partial_result"`, with the same assignment and attempt IDs
and the explicit version). Pass the returned `partial_result` objects to the
recipe below. Do not apply a delta against the latest available report, a
different attempt, an absent base, or a merely remembered summary.

<!-- reconstructProvisionalStatuses -->
```js
function reconstruct(base, next) {
  if (base.assignment_id!==next.assignment_id || base.attempt_id!==next.attempt_id
      || base.version!==1 || next.version!==2 || base.status!=="provisional" || next.status!=="provisional")
    throw Error("wrong publication identity");
  const old=JSON.parse(base.result.evidence), wire=JSON.parse(next.result.evidence);
  const status=x=>["pass","fail","unknown"].includes(x);
  const ids=x=>/^F[0-9]{2}$/.test(x);
  const record=x=>x&&typeof x==="object"&&!Array.isArray(x);
  const valid=x=>record(x)&&Object.entries(x).every(([id,value])=>ids(id)&&status(value));
  if(!valid(old))throw Error("invalid base snapshot");
  if(Object.hasOwn(wire,"base")){
    if(!record(wire)||Object.keys(wire).sort().join()!=="base,remove,set"||wire.base!==base.version
        ||!valid(wire.set)||!Array.isArray(wire.remove)||new Set(wire.remove).size!==wire.remove.length
        ||wire.remove.some(k=>!ids(k)||!Object.hasOwn(old,k)||Object.hasOwn(wire.set,k)))
      throw Error("invalid delta");
    const result={...old};
    for(const k of wire.remove) delete result[k];
    return Object.assign(result,wire.set);
  }
  if(!valid(wire))throw Error("invalid full snapshot");
  return wire;
}
```

Keep the native reports and their source references and limitations. The
reconstructed map is provisional before and after recovery; acceptance
still depends on the separate source-backed receipt. If a consumer does not
have this decoder or needs an independent snapshot, publish the full map.

## Recover progress from a cut-off worker

A typed bound worker that never publishes a partial result still leaves the
parent retrievable progress. After every 25th model generation of the attempt
KD4 publishes a provisional partial result whose summary starts `Host periodic
partial at generation N (period 25)`. Its sources are the newest eight
recorded tool outputs (call ID and SHA-256 of the recorded output text, not
worker claims) and its limitations say it is host-synthesized, not worker
analysis. Retrieve it like any partial result; it never accepts, seals or
completes work, so a provider error, interruption or restart leaves the
receipt and attempt state unchanged and the attempt still needs its own
receipt or a decision. It stays in the partial-result journal and renews the
worker's lease, but does not end a parent's `wait_agent` or request a model
continuation. Worker-authored partial results still notify waiters. A host
checkpoint is not the full read history: the task record remains the source
for the complete list of recorded calls.

An ordinary `wait_agent` does not redeliver a worker publication the same
caller has already retrieved through the native partial-result tools, even
after reconnecting. Consumption is tied to that exact version and producer
attempt, not to the assignment's latest version or the wait cursor. Unread
publications and later blockers still wake the parent. Exact journal reads
and intentional cursor replay remain available.

Host rows are numbered apart from a worker's own publications, from version
1,000,001, and never advance the `expected_version` a worker holds: its first
partial result is version 1 and each later one follows the version it
received, with or without a host row. KD4 writes a host row only while the
attempt has no partial result from the worker, so one never follows it.
Without a version, retrieval returns the worker's latest partial result if it
published one, else the latest host row; request a host row by the exact
version its observation names. A worker that passes a host row's number as
`expected_version` is refused with that explanation. The generation count
belongs to the session's current attempt, so a new attempt or a reloaded
session counts again from the start.

## Dispatch only after evidence is ready

For a root's typed spawn with one live, current typed prerequisite in the
same workspace, KD4 can wait up to three seconds for a durable receipt change
before reserving a slot or creating the downstream assignment. The original
admission check still decides whether the receipt, current source, and
permissions allow launch. No queued job survives a cancellation or restart.
If the dependency is not eligible or does not become ready in time, the
normal admission/refusal path applies. For longer waits or multiple
prerequisites, use selected completion waits and exact applicable receipts
before sending the downstream request. Do not replay an uncertain dispatch.

Ordinary workers receive a task capsule by default instead of the parent's
history. The launch capsule may omit an empty diagnostic source manifest;
its hash and dependency pins remain, and the stored capsule is unchanged.
Typed contracts and nonempty source manifests retain their launch data.
Committed capsules are immutable: reads still accept capsules stored before
`workspace_strategy` was removed, when that field is the only difference
from the current canonical form.

When a typed worker reads its own task, `get_agent_task` returns the
assignment and current attempt without replaying the immutable launch capsule
if exact recovery was retained. Read `bootstrap_recovery.artifact_id` with
`read_tool_output` and its supplied JSON pointer when the original capsule
is needed. If retention fails, the capsule stays inline. Explicit receipt
handoffs retain their existing recovery paths; the launch capsule is not
authority for an amended attempt.

### Settle an already-running redundant assignment

Prevent duplicates before launch where possible. If two owned read-only
assignments are already running, check the winner's exact sealed attempt against
the current source and the loser's full scope, evidence requirements and
remaining work. Do not abandon work that still owns a distinct obligation,
independent check, pending command or external side effect.

For a conclusively superseded assignment, call `agents.abandon_agent_task`
with its assignment ID and the reason. Confirm the returned receipt names the
intended attempt and has status `abandoned`; reconcile a refusal or uncertain
outcome rather than repeating it blindly. Use the current winner as evidence,
not the abandoned receipt. `interrupt_agent` alone stops a turn and is not
a durable assignment disposition. A selected wait can observe the abandonment.

### Preserve independent verification

Declare what independent observations and judgments are required **before**
dispatch. Where the contract permits, stop requesting more reviews when all
of those requirements already have applicable exact receipts. Check the
current source identity of each source-bound observation before skipping an
optional review. Distinct agents or attempt IDs are not enough: copies,
aliases, a shared underlying observation, conflicts, and missing, blocked,
or stale proof do not satisfy an independent requirement. Run the review
when required; never use this rule to waive an explicit reviewer, verifier,
or gate.

Assign final synthesis once, normally to the coordinating root. Ask workers
for their scoped conclusions, evidence, limitations, and unresolved work.
The owner reads the exact receipts and integrates those contributions into
one final report. Keep separate reviews and user-requested independent
reports; omit only duplicate drafts of that same synthesis.

For an ordinary worker's complete, deterministic handoff, use [Code Mode
direct delivery](../code-mode-protocol/src/description/exec_reference.md)
when the same successful cell can acquire the required evidence and render
the entire agreed result. This avoids a follow-up turn that only restates the
cell output. Keep ordinary final synthesis when judgment, unresolved work,
or additional verification remains. The parent still waits for and checks
the exact sealed attempt; direct delivery does not accept the result or
replace an explicitly required typed receipt.

### Mechanical evidence identity

A delegated `validation_execution` criterion can require current evidence from
an exact command. List the exact argv as a JSON-encoded string both in the
criterion's `evidence_policy.required_evidence` and in the assignment's
`required_evidence` list. The parent runs this command to attach native evidence
to the active assignment. Workers can run other permitted commands under
inherited permissions and report their results; those reports do not replace
this native evidence. The current input-bound producer accepts a local, direct, noninteractive `node.exe --check <file.cjs>`
(or `-c`) with an absolute executable path and canonical, bound input paths. Run
it while the matching attempt is active; the original native launch must settle
successfully with exact output and a complete input binding. Workers may cite it
or let the receipt tool bind a unique match on a completed draft without
explicit validation call IDs or criterion evidence references. A writable assignment still
requires owned source inspection.

For plan inventory, use an explicit `validation_argv` list, then cite the
command's `validation_receipt_id` to mark the item `verified`. This handle is
owned by the same thread and does not expire on turn change, compaction or
process restart. When consumed, the harness checks the exact workload and
reobserves the source and executable revisions. Unbound historical command
receipts and caller-authored coverage do not qualify for current credit.
This is receipt applicability for the observed workload, not a claim of
repository-wide correctness.

### Return compact structured handoffs

Compact handoffs are opt-in. Keep the existing worker report format unless
the coordinating parent explicitly requests a compact handoff at dispatch.
For an internal read-only assignment that needs finding rows rather than a
report, agree on the receipt shape and ask for one JSON object as the entire
final response, without fences or prose:

```json
{"v":1,"findings":[{"id":"F01","disposition":"confirmed","claim":"The reader omits the last row.","evidence":["src/reader.rs:41–47 @ <source SHA-256>"]},{"id":"F02","disposition":"blocked","claim":"Need the original capture.","evidence":[]}],"unresolved_ids":["F02"]}
```

Each finding is an object with `id`, `disposition`, `claim`, and an `evidence` array. Use the original
finding IDs and the agreed disposition vocabulary. Keep a short claim or
exact blocker per finding. Evidence references must identify
the source revision and selection, or the producing thread, retained artifact
and selector where applicable. Check that the parent can recover them. List
every outstanding ID even if it also has a finding row. An absent row is not
a pass; use empty arrays only when there is nothing to report in that field.

The host seals the message-only worker's final response. After a selected
`wait_agent`, use its exact `result_recovery` with `get_agent_task` and check
the assignment ID, attempt ID, receipt status and blockers. Read
`receipt.summary` as JSON only for an agreed handoff with a completed,
unblocked receipt. In a [read wave](agent-read-wave.md), preserve each request
ID, its producer mapping, and the wave's pending, unavailable and admission
failure rows. Use the full exact receipt for a non-completed report or to
inspect host blockers. The payload's `unresolved_ids` are distinct from
uncollected wave requests and from the host's terminal status.

Reconcile the schema and IDs against the assigned scope before integrating
rows. Keep malformed, missing, conflicting or stale data unresolved; inspect
the exact retained receipt or cited evidence rather than treating a blank
projection as success. A valid payload is a worker claim, not acceptance or
verification. Do not ask the worker to restate it in a second narrative.

Explicit typed assignments still use `submit_agent_receipt` with truthful
status, criterion results, native evidence references and blockers. If
structured finding details already live in a provisional result, cite its
exact assignment, attempt and version rather than copying the details into
the final response. Keep any separate report that the task actually requires.
