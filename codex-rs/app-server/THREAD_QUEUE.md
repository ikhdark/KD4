# Thread follow-up queue

The local app-server implements the Desktop queue contract without changing
version gating:

| Method | Parameters (in addition to `threadId`) | Response |
| --- | --- | --- |
| `thread/queue/list` | optional `cursor`, `limit` | `data`, `nextCursor`, optional `snapshot` |
| `thread/queue/add` | `input`, optional `clientUserMessageId` | `queuedSubmission` |
| `thread/queue/update` | `queuedSubmissionId`, `input` | `queuedSubmission` |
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
