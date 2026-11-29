# App-server crate boundaries

`codex-app-server` owns process startup, database initialization, transport loops,
shutdown coordination, and the public in-process API. Its public entrypoints and
transport/authentication exports remain the compatibility facade for callers.

The implementation is split into local workspace libraries:

- [RPC](../app-server-rpc): outgoing messages, connection sessions and RPC gates,
  request serialization, and RPC errors.
- [Configuration](../app-server-config): configuration loading, mutation and
  refresh ownership, plus API conversions and warnings.
- [Execution](../app-server-exec): command/process RPC adapters and their bounded
  session ownership, delegating execution to the existing process engines.
- [Handlers](../app-server-handlers): request dispatch, thread lifecycle/state,
  event bridges, and remaining endpoint services.

Dependencies point from this runtime to handlers, from handlers to execution,
configuration and RPC, and from execution to configuration and RPC. None of these
libraries depends on this runtime crate. Existing protocol and transport crates
continue to own wire types and transport mechanisms.

Runtime crates depend directly on `codex-app-server-protocol-types`; handlers also
use `codex-app-server-protocol-projection` for event mapping and history replay.
`codex-app-server-protocol-schema` owns generation, and `codex-app-server-protocol`
remains the compatibility facade and schema-export CLI package. Runtime-only
consumers do not depend on that tooling facade.

The [thread follow-up queue contract](THREAD_QUEUE.md) is implemented by the
handlers crate.

With no local listener, standalone startup in persisted remote-control
mode requires an enabled persisted preference. Preference resolution shares
the startup deadline; cancellation or expiration stops startup and shuts
down the remote-control listener task. An enabled preference admits startup,
but does not establish a remote connection.

Standalone graceful restart has a reply-only cleanup phase. The runtime stops
new RPC admission and server request publication, then continues receiving
responses and errors for already-published requests from their authorized
peers. Connection retirement and terminal output continue under the existing
shared shutdown deadline. A previously queued server request is not proof
that a peer received it; unsent requests settle as delivery failures.

The `thread/search` endpoint matches persisted user and assistant
message text and returns excerpts. It does not return matches from tool calls,
command output, or diagnostic records. Use `thread/list.searchTerm` to filter
thread titles and cached previews instead.

The [request registry](../app-server-protocol-types/src/protocol/common/client_requests.rs)
is the authority for experimental opt-ins. `project/*`, paginated thread
history (`thread/turns/list`, `thread/items/list`), thread search, elicitation
and background-terminal requests, `collaborationMode/list`, `environment/info`,
and fuzzy file-search sessions have no method-level experimental gate. Remote-control
requests and connection-owned `process/*` requests remain negotiated, as do process
output and exit receipts. `thread/settings/update` requires the
same negotiated capability as `thread/settings/updated`: the response acknowledges
enqueueing, and the notification confirms the applied settings. A subscribed
client can send a fresh `updateId` and match the connection-local
`thread/settings/updated` (applied) or `thread/settings/updateRejected`
(rejected after enqueueing) by both thread ID and update ID. Start observing
before sending the request: the notification may precede the RPC response.
A settings snapshot without the matching ID is not a receipt. If the
connection closes or no receipt arrives, application is unknown; do not
assume failure or retry automatically. Other notification and field
negotiation remains separate.

When full history reopens a legacy collaboration result, `agentsStates` may
include a `completion` object containing the original gate status, reasons,
and evidence path. This is historical data, separate from whether execution
finished or errored. Current runs do not produce this retired gate data.

`thread/rollback` returns the durable post-rollback history. Its turn statuses
use the same stale-turn projection as history reads: only the matching live
turn can remain `inProgress`. Completed and failed turns, items, and ordering
are unchanged by that status projection.

For pending `turn/interrupt` requests settled by the terminal listener,
response enqueueing shares one deadline across the pending replies. A reply
that misses the deadline is not enqueued and its connection is failed for
delivery. A reply enqueued before the deadline is not a client receipt. See
[terminal diagnostics](../turn-timing/README.md#opt-in-owner-journals-and-client-hooks)
for the observation boundaries.

When `thread/metadata/update` returns `data.reason: "gitCompatibilityPending"`,
`metadataCommitted: true` means the SQLite update already committed.
`outcomeUnknown: true` means the rollout write may already have landed.
Neither outcome authorizes retrying the mutation (`retryable: false`).
`intentId` is a decimal string so clients can preserve the exact ID.
See [thread Git metadata and rollout compatibility](../state/README.md#thread-git-metadata-and-rollout-compatibility)
for recovery.

For an explicit request to retrieve an already recorded answer by thread and
turn ID, clients can call `thread/read` with `includeTurns: true` rather than
start a model turn. Check the returned thread and turn IDs, completed status,
and the expected answer item before using it. Missing or ambiguous history
is not a successful lookup; keep the ordinary turn path available for work
that actually requires inference. This does not route free-form chat input.

When two independent branches are authorized to inherit the same completed
parent history, use [`thread/fork`](../app-server-protocol-types/src/protocol/v2/thread.rs)
on the original parent for each child instead of replaying the same seed turn
in separate parents. Keep each child's turns on its own thread. This avoids
duplicate inference for the seed; it does not share a provider response ID
between siblings or guarantee provider prompt-cache hits. Start independent
roots when the histories or authority differ.

When authorized to create a command working directory, prefer
`fs/createDirectory` over a shell preflight. Use an absolute path and require
success before launching there. Omitted or `null` `recursive` defaults to `true`;
pass `recursive: false` when only the leaf may be created. Recursive creation
accepts an existing directory; nonrecursive creation can report `AlreadyExists`.
An obstructing file is an error, not permission to overwrite it, substitute a
different working directory, or restart an unrelated process.

## Configuration provenance

Use `config/read` with `explainPaths` to explain up to 16 dotted configuration
keys, for example `{"explainPaths":["model_context_window","sqlite_home"]}`.
It uses the same layer selection and merge rules as an ordinary read. Pass
`cwd` when explaining a particular project's layers.

In provenance mode, only the `provenance` map carries setting data: `config`
has no configured values, `origins` is empty, and `layers` is omitted even if
requested. Each path has a `resolution` and low-to-high precedence `steps`.
Layer ordinals distinguish sources of the same kind without returning their
paths, names, reasons, or versions. A step can be `won`, `overridden`,
`disabled`, or `removed` by structural replacement. A container has candidates
rather than a single winner; request a leaf to explain a specific value.

Only `model_context_window`, `model_auto_compact_token_limit`, and
`analytics.enabled` may expose correctly typed scalar values.
Other explicit values and runtime fallback values are redacted. The runtime
fallback sources currently explained are `CODEX_SQLITE_HOME` or the Codex home
for `sqlite_home`, and the Codex home log directory for `log_dir`. For other
keys, the trace describes the layer stack, not downstream runtime defaults or
policy constraints. Explain requests reject an empty path list and omit
configuration contents from load and validation errors. `config/read` without
`explainPaths` omits `provenance`.

## Reasoning effort in explicit client workflows

A client can vary effort by phase without changing the thread's model. Pass a supported `effort` in
[`turn/start`](../app-server-protocol-types/src/protocol/v2/turn.rs): use low for
routine, bounded work; medium for implementation; and high for diagnosis,
architecture, or a repair phase triggered by an observed verification failure.
Keep the caller's explicit effort override and use its ordinary setting when the
phase is unknown or the model does not support the selected effort. Do not infer
a phase from model text or checklist labels.

The override persists: omitting `effort` does not reset it. Set it explicitly on
each phase transition and restore the original effort on the next ordinary turn
if reusing the thread. On supported Responses Lite routes, a configuration update
can carry the latest effort while the top-level reasoning field stays pinned;
the top-level field alone does not establish the phase's effective setting.

## Soft reserve for explicitly optional client work

A client that submits its own phases can defer a discretionary `turn/start`
when its soft token target would leave too little room for mandatory phases.
The caller must explicitly classify the discretionary phase as deferrable.
Do not infer that classification from elapsed turns, model text, or a plan label.

Use [thread token usage](../app-server-protocol-types/src/protocol/v2/thread.rs)
from the latest settled turn for the matching thread and turn IDs. Subtract
the thread total at workflow start to obtain `spent`; do not sum cumulative
updates. `remaining_required` and `optional_cost` are client estimates in the
same input-plus-output token units. If any input is unknown, use the client's
ordinary policy rather than treating it as zero.

```python
def should_defer_optional(spent, soft_target, remaining_required, optional_cost):
    values = (spent, soft_target, remaining_required, optional_cost)
    if any(type(value) is not int or value < 0 for value in values):
        return False
    return spent + remaining_required + optional_cost > soft_target
```

Apply this decision only before starting a discretionary turn. Record a
deferred turn as not run, not completed. Continue required work, including
newly discovered work, even if the estimate was wrong or the soft target
has already been exceeded. This does not interrupt live turns, change
server admission or retry behavior, reserve provider quota, or estimate a bill.

## MCP OAuth completion correlation

Explicit `mcpServer/oauth/login` responses include an optional `loginId`, echoed
by `mcpServer/oauthLogin/completed`. Match attempts by this ID rather than server
name or arrival order; overlapping attempts can finish out of order. Older peers
and automatic plugin logins may omit it. Existing server/thread fields remain.

## Hooks listing diagnostics

In the bounded runtime journal, stdio and remote-control `hooks/list` ingress
and the catalog owner phases share one operation ID. Use the typed wire request-ID
hash on ingress to match the client call. Other transports keep catalog phases
without claiming an ingress join. This does not record cwd strings, change
hook discovery or imply client consumption.

## Choosing a verified build artifact

The ordinary `item/tool/requestUserInput` dialog can hand off one of two
previously verified build artifacts. The [request input handler](../core/src/tools/handlers/request_user_input.rs) binds the
two paths and SHA-256 values in displayed order. If the reply contains the
explicit option index and matching label, the handler rechecks both files
through the existing sandboxed checksum owner. The turn can then return the
selected path, digest and size without another model request. It does not
execute, copy, install or publish the file.

Missing or inconsistent selection metadata, free-form replies and changed
artifacts keep the model continuation. Older clients can keep sending answer
strings. Ordinary prompts and approval dialogs retain their existing behavior.

## Reconnecting to a pending artifact picker

When Desktop rejoins a running thread with `thread/resume`, app-server can
replay a still-pending artifact picker even if its last recipient disconnected.
The replay uses the original request, item and question IDs and the original
ordered options; replies use the existing `selectedOptionIndex` field. Only
a current recipient of that request can answer it. Reconnecting does not
extend the host deadline or restore a completed, dismissed or canceled picker,
and it does not resume a picker after an app-server restart.

The [artifact handoff owner](../core/src/tools/handlers/request_user_input.rs)
still revalidates the offered artifacts before returning a selected path.
Free-form replies and changed artifacts remain on the fallback path. Ordinary
user-input requests and approvals keep their existing disconnect behavior.

## Mobile RPC boundaries

Experimental RPC capability is per logical connection. Remote-control
temporary failures use error `-32002` with `data.reason`, `retryable: true`
and an optional RFC 3339 `retryAt`. An authoritative managed denial is not a
temporary service cooldown. `fs/watch` capacity failures use `-32003` with the
limiting scope; unwatch releases capacity. Live fuzzy-search sessions (32 per
connection, 256 per server) and `process/spawn` sessions (128 per connection,
1024 per server) are bounded the same way: `-32003` with `data.reason`
`fuzzyFileSearchSessionCapacity` or `processSpawnCapacity`, `data.scope`
`connection` or `server`, and `retryable: false`. Stopping a fuzzy-search
session releases its capacity. Process capacity is released after terminal
cleanup or connection close, not on the kill reply. File reads still require an absolute
path in the selected host environment, not a phone-side display label. A
filtered `thread/list` page may be empty with a continuation: keep reading
until `nextCursor` is null.

## Opt-in mobile folder/Git discovery diagnostics

After separately publishing the backend, enable the existing runtime journal in
the backend's launch environment with `CODEX_RUNTIME_OBSERVATIONS_DIR`
pointing to an existing absolute private capture
directory (normally under `KDR/captures/`). Leave `CODEX_RUNTIME_OBSERVATIONS`
unset or set it to `1`; other values disable capture. Publishing alone does not enable it.
These launch-time settings require a new backend process; do not interrupt a
running app or chat without authorization. No phone-app replacement is needed.
The [native admission receipt](../turn-timing/README.md#mobile-backend-admission)
identifies the producer and its resolved startup-policy projection, not the live
Desktop connection or the complete backend configuration.

Reopen the phone's Git panel and switch workspaces. The journal correlates
`mobile_rpc_received`, admission/handler outcomes, `mobile_directory_path_decoded`
and `mobile_file_read_*` records by `operation_id`. Directory observations retain
the incoming/decoded path's SHA-256, byte count and syntax class, filesystem error
kind/OS code, response-budget failures, entry count and whether `.git` was returned
as a file or directory. Hash the exact known workspace-path UTF-8 string to compare
its fingerprint. No raw paths, other entry names, contents, commands, credentials
or error-message bodies are added by these diagnostics.

Only transport-identified remote-control requests receive these observations.
Existing journal caps and failure behavior remain in force. An abandoned span,
overflow, missing events or absent phone observations is incomplete evidence,
not a successful lookup. Handler completion is not a phone-rendering or delivery
acknowledgment. This instrumentation diagnoses discovery; it does not change
filesystem responses, permissions or limits. For the original observations and disposition, see the
[mobile Git-panel case](../../../KDR/audits/closed-cases/mobile-git-panel-20261115/current-findings.txt).
