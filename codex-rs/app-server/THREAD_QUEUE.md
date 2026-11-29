# Thread follow-up queue

The local app-server implements the Desktop queue contract without changing
version gating:

| Method | Parameters (in addition to `threadId`) | Response |
| --- | --- | --- |
| `thread/queue/list` | optional `cursor`, `limit` | `data`, `nextCursor`, optional `snapshot` |
| `thread/queue/add` | `input`, optional `clientUserMessageId` | `queuedSubmission` |
| `thread/queue/update` | `queuedSubmissionId`, `input` | `queuedSubmission` |
| `thread/queue/replace` | `queuedSubmissionId`, `expectedRevision`, `input`, optional `operationId` | `queuedSubmission`, `obsoleteModelRequestsPrevented` |
| `thread/queue/replace/status` | `operationId` | `receipt` (object or null) |
| `thread/queue/delete` | `queuedSubmissionId` | `deleted` |
| `thread/queue/reorder` | `queuedSubmissionIds` | `{}` |
| `thread/queue/start` | `queuedSubmissionId` | `turn` |

Each queued submission contains `id`, `clientUserMessageId`, and the original
typed `input`. Mutations notify subscribed connections with
`thread/queue/changed` (`threadId`, optional `revision`). Reordering moves listed
entries to the front and preserves the relative order of omitted entries. Duplicate or unknown
IDs reject the whole reorder. Pagination cursors are revision-bound; restart
pagination when the queue changes.

The list snapshot exposes `revision`, `paused`, `pendingStart`, and bounded recent
`acceptedSubmissions` receipts mapping queued submission IDs to turn IDs. An
absent snapshot on an older peer, or an ID missing from the bounded receipts, is
unknown or expired evidence, not proof of rejection or permission to resubmit.

## Replace queued request (prototype)

An app-server client can explicitly replace a queued follow-up that has no
`clientUserMessageId`. This limits the prototype to queue-to-new-turn
submissions; the Desktop's client-keyed Send now/steer path and existing
Update action are unchanged.

Use the submission ID and revision from the same list snapshot. The server
checks both under the queue admission lock and replaces the typed input
(including any sealed attachment) in the original slot. This does not start
a turn, enqueue a second submission, or compare prompts for similarity.
If dispatch has claimed the entry or it is no longer pending, the action
rejects with `submissionDispatchInProgress` or `submissionNotPending` and
does not submit either version. A stale revision while the target is still
pending rejects with `queueRevisionMismatch`; a client-keyed entry rejects
with `submissionSupportsSteer`. Do not fall back to adding a new entry on
refusal or an unknown outcome.

A committed change returns `obsoleteModelRequestsPrevented: 1`; an exact
no-op returns `0`. This counts obsolete queued turn dispatches suppressed,
not provider retries, billing, or a promise that the replacement will run.
A changed replacement increments the queue revision; unchanged input does not.

### Recovering a lost replacement reply

Before sending a retryable replacement, keep its identity and request. Set
`operationId` to the decimal `expectedRevision`, a colon, and a fresh canonical
lowercase UUID (for example, `12:550e8400-e29b-41d4-a716-446655440000`).
The ID is scoped to the thread and cannot be reused with a different revision.

If the reply is lost, call `thread/queue/replace/status` with that thread and
operation ID, without resending the replacement. A receipt reports the original
`queuedSubmissionId` and `obsoleteModelRequestsPrevented` (including zero for a
committed no-op), not whether the submission is still queued. The receipt and
replacement commit together and survive reconnects and process restarts.
`receipt: null` means unknown: the operation may not have committed, may still
be in flight, or its receipt may have expired. A missing receipt or a failed
lookup does not prove the replacement failed. Do not automatically resend the
replacement, add a submission, start a turn, or mint a new operation ID on
that basis. Older peers and calls without an operation ID do not provide this
receipt.

An exact repeat while the receipt is retained returns the original response,
even after later queue changes, without writing the queue, issuing another
change notification, or rereading local attachments. Reusing the operation ID
with a different target or typed input is rejected with
`replacementOperationConflict`. Up to 100 recent receipts per thread are
retained, subject to the queue's storage limit. A receipt cannot be evicted
while its original revision is still current; if a new receipt cannot be
stored safely, the operation is rejected. After expiry the original revision
cannot admit a new change.

## Execution and persistence

- Queuing by itself never steers or interrupts the active turn. Normal completion
  starts the next entry through the existing turn-start admission path, using
  current thread settings and the submitting connection's capabilities.
- Send now on an active Desktop turn passes the queued entry's
  `clientUserMessageId` to `turn/steer` to match the queued entry. The active
  turn receives the request's input. The queue lock and durable steer receipt
  prevent automatic follow-up from starting that entry again. The Desktop's
  subsequent delete acknowledges the completed steer; it does not affect other
  queued entries. A refused steer does not
  consume the pending entry.
- Interrupted or failed turns pause the queue. An explicit queue start resumes
  it. Rejected starts retain their input. Automatic starts require the submitting
  connection to remain subscribed.
- SQLite retains pending input across process restarts. Reopening a chat does
  not itself execute stored prompts; use queue start/send-now to resume them.
  Ephemeral and archived threads do not accept queued input.
- A per-thread OS file lock covers storage changes and core admission without
  holding a SQLite write transaction across core calls. Locks are released by
  the OS on process exit. Pending admissions retain their reserved turn ID;
  recovery checks live and persisted history before restoring or consuming the
  entry, and pauses the queue for explicit resumption.
- If recovery confirms that a still-pending start's recorded input belonged to
  a turn removed by rollback, the queue retires the entry without replaying it
  or adding an accepted receipt. Already-settled accepted receipts are unchanged.
  Input with no confirmed handoff stays queued for explicit resumption once the
  start is no longer in progress.
- Retried adds with the same client message ID and unchanged input return the
  existing pending entry or retained accepted receipt's submission. Different
  input under a retained ID is rejected; deduplication is not an unlimited history.
  Starting a retired submission by its exact ID or adding with its retained
  client message ID returns an error with reason `submissionRolledBack`,
  `queuedSubmissionId`, and `turnId`. To send the prompt again intentionally,
  add a new queue submission with a new client message ID. Rollback outcomes
  store identities only, are retained for at most 100 entries per thread, and
  can expire earlier under the storage limit. They are not accepted receipts
  and are not included in the list snapshot.
- Local images are decoded and snapshotted before durable acceptance. Public
  queued input retains the original typed paths, but queue starts use the
  sealed content rather than rereading mutable files. Legacy queued images without a
  snapshot must be updated before they can start.
- Each thread is limited to 100 entries and a 16 MiB persisted queue payload.
  Existing turn-input validation also applies.

The schema migration is additive and thread deletion cascades to its queue.
Installing a rebuilt local binary and restarting Desktop are separate activation
steps; editing these sources does not update the running application.
