# Cargo observations, wire version 1

This is a diagnostic channel, never a validation or trust channel. Neither
Cargo nor KD4 imports, calls or requires the offline reader.

## Ownership and boundaries

* The validation handler classifies the resolved direct program with the
  managed-lane parser, after preflight. `cargo_admission` records reservation
  outcome at that gate, not authorization, launch, a repair proof or reuse.
  Refused means no permit, not necessarily unchanged inputs. The owner alone
  identifies an interruption retry. Earlier refusals and shell descendants
  aren't in this population.
* The local unified pipe observer creates a fresh pagefile section while the
  requested Windows root is suspended. The PID addresses the section only;
  identity is the observed root instance plus dispatch execution ID, thread,
  turn, call, and optional parent/cell/runtime IDs. A collision is refused.
  Cargo claims its root or immediate dispatcher section once. No flags,
  environment switches, altered compiler arguments, stdout or stderr. No
  attempt to census unrelated processes. A same-user process could forge
  observations; these are not attestations. TTY, remote, other wrappers,
  shell-nested builds, other executables and unobserved roots are not covered.
* [Writer](kd4_observation.rs) and [receiver](../../../codex-rs/utils/pty/src/process_observation/cargo.rs)
  agree on two atomic u64 header words (writer PID, attempted reservations)
  followed by 16,384 seven-word slots. 917,520 bytes mapped per eligible
  root. Each row is [sequence, us, kind, unit, a, b, c]; use lossless integers.
  Sequence is one-based reservation order; a release-store publishes it last.
  Microseconds are on the writer's monotonic clock from channel initialization,
  not timestamps in the host, model or journal clock. Concurrent reservations
  need not be in timestamp order. Unit is a keyed, invocation-local hash of
  the interned unit, never an address or a cross-build key. Zero in unused
  fields is padding. No compiler command text, env values, URLs or bodies.
* The confirmed-exit path in `core/src/unified_exec/async_watcher.rs` consumes
  slots once, before publishing command End. Missing writer, partial slots,
  count mismatch, unknown version/kind, open job, lost terminal or saturated
  detail must not be interpreted as successful zero work. Crashing the host
  before this handoff can lose the in-memory trace. Coverage starts at observed
  admission/creation, not an inferred total of all intentions.
* SessionDiagnostics schema 1 observations use kind `cargo_execution`, data
  containing `trace`, process status, host duration when known, and command
  correlation. Ordinary recorder encoding uses the native inline cutoff,
  content-addressed large bodies and the same payload sync, retention and
  compression owners as other diagnostics. Archive/export must include the
  referenced objects. Standalone index bytes are insufficient.
* KDR `src/rollout/reader.rs` verifies and hydrates before `session.rs` folds
  the thread. `src/build_activity.rs` retains original numeric evidence under
  `session.cargo`, derives `metrics.cargo.details` (join by instance) and
  `metrics.cargo_associations`. Durations in comparison rows are ms; *_us
  fields retain microseconds. `compare::rows_from_metrics` supplies optional
  rows to the shared registry; `report`, `ab report`, and the binary report
  formatter consume that registry. Units and observed partial results remain
  drillable when comparisons are unavailable. No cross-session cost inference.

## Payload dictionary

Numbers below denote kinds, not stable ordering across threads. The named
overlays are the exact call sites and field order. Unless stated otherwise
counts are direct event counts, not rates. Missing spans stay unknown.

| Question / owner | Kinds and payloads | Interpretation |
|---|---|---|
| Startup and dispatch / [performance](performance.json) | 100 main, 101 logging ready, 102 global context ready, 103 jobs setup, 104–105 alias expansion, 106 builtin/manifest/external, 107 proxy, 109 exit code and path | Exit offset includes connection setup; excludes dispatcher lifetime. Not all early exits reach 109. |
| Resolution / same | 110–111 workspace, 112–116 feature resolution, 117–119 previous resolution, 120 input counts, 121–123 rounds and readiness, 124 solver us, resolved nodes, rounds | 124 sums only completed solvers. Nested phases aren't additive. |
| Plan / same | 130 jobs/graph-only/dry-run; 131–139 interning, context and runner stages incl. 137 create-context us and success; 140 graph index/mode/degree; 141 dependency/ordinal; 142 requested or scrape root/ordinal; 143 export us/nodes/edges; 144 host/proc macro/custom-build bits, feature count, package-name bytes; 145 ordinal and two LE words of name; 149 compile us/result | Graph edges are not a scheduling or invalidation claim. 143 measures export, not total instrumentation overhead. |
| Rebuild / [freshness](freshness.json) | 200 Cargo decision code, causal index if 23, force/mtime/fine-grained flags; 201 old/current short hash and comparison status; 202 fingerprint index/filesystem state/causal index; 203 child index/ordinal/metadata+public bits; 204–205 location association and invalidation; 206 index/post-build hash/write status; 210–212 rustdoc merge identity and outcome | Previous value known only for 201 status 0/1. Status 2–5 = missing, read failure, empty, malformed. 206 status 0 = both writes returned, not proof of durability. Decision and filesystem reason are separate. Use actual 307 for dirty/fresh starts. |
| Scheduler / [scheduling](scheduling.json) | 300 slots/inherited server/keep-going; 301 enqueue; 302 dependency and metadata flag; 303–304 queue stages; 305 ready; 306 dispatch; 307–308 worker start/end by job; 309 running; 310 artifact boundary; 311 released successor, predecessor and metadata bit; 312–315 error, queue completion, helper error and active count | Active jobs differ from live compilers. Last-finish chain follows observed last releases, including pipelined metadata. It isn't a longest path or a savings estimate. |
| Waiting / same | 320–325 token request, delivery, ownership, release and ready/active snapshots; 326 receive us and wake class; 330–331 unit lock/downgrade us; 332 file-lock try result; 333–334 contended acquisition us; 335 bounded sends count/total/max us | Queue receive includes productive execution elsewhere. Not CPU idle or exclusively jobserver waiting. Lock purpose is not always observable. |
| Executors / [process events](process-events.json) | 400/401 rustc executor, 402/403 rustdoc, 404/405 build script; finish = success, exit-code presence and bits. 406 metadata, 407 native section boundary when supplied, 408 linker selection | Executor spans include wrappers, IPC and capture; not process-internal phase or linker durations. Compiler union merges overlapping half-open 400/401 intervals within an invocation. Per-unit work and script work sum paired durations. |
| Outputs / same | 410–412 publication batch, result, output index/flavor/action; 414–416 dep-info translation/timestamps; 417–418 runner dep-info; 420–425 build output origin, parsing, rerun/link metadata, reuse; 430–431 runner boundaries | Publications count successful batch returns, not unique files, writes, bytes or native reuse. Configured incremental state isn't confirmed reuse. |

### Other joins and coverage

Command associations use the observed Cargo argv executable, not console text.
The top-level call or Code Mode parent maps to its normalized sampled call.
The native diagnostic origin has to agree with thread, turn and logical ID
before exposing the physical attempt. A current request owner is distinct from
an adjacent generation. Request work is per-turn dispatch-to-receipt interval
union excluding tool spans (including user waits); sums across turns are
work, not tree elapsed. Repeats mean identical displayed argv and cwd in the
same turn, not matching input revisions. The first strictly later dispatch
after a nonzero exit is temporal only. These cohorts can overlap.

The startup journal link resolves the thread-scoped v1 runtime-async lane.
KDR checks the PID/clock, segment linkage, lane sequence, row clocks and span
owner. Start and finish join on event ID. Work ns is finish occurrence minus
operation start; admission/queue delay, flush, payload, index and namespace
sync are distinct facts, not disjoint fractions. Writer lifetime includes idle.
A live writer need not have ended yet. Linked journal loss invalidates covered
work comparisons without erasing observed counts. Other lanes are not inferred.
