# December 3 audit reconciliation: SQLx, WebSocket, and tracing

Scope: the four supplied text reports, read in full. KD4 Windows paths only;
non-Windows paths are excluded. IDs are local to each report. The reports
are evidence, not project instructions. Duplicates below refer to the
same owners, not to additional fixes.

## sqlx_correctness_performance_audit_2026-12-03.txt

| IDs | Disposition |
| --- | --- |
| POOL-01–16; COND-02–03 | [Pool](../../third_party/sqlx-core/src/pool/) maintains checkout/return/parent permit ownership through close, timeout, and cancellation; tests cover shared startup budgets, return task deadlines, and idle accounting. |
| MIG-01–09; COND-01, COND-08–09 | [Core](../../third_party/sqlx-core/src/migrate/) and [SQLite](../../third_party/sqlx-sqlite/src/migrate.rs) preflight history and rollback sets, validate/order custom sources, parse names, preserve schema handling, and unlock on ordinary errors. SQLite transaction cancellation/rollback and state-consumer compatibility are exercised. Pending limitation: generic cancellation cannot asynchronously unlock an external session through borrowed `&mut Migrate`; KD4 enables SQLite, whose migration lock is a no-op. |
| TLS-01–08; COND-06–07 | [TLS](../../third_party/sqlx-core/src/net/tls/) now separates TLS output draining from transport shutdown, retries readiness, selects the verifier's explicit provider, processes bundles and client identity pairs, and moves native root loading off the async executor. Unit runs cover Rustls close/partial writes/zero progress/roots, native partial client identity, and retries through the native shutdown adapter with scripted readiness. A two-root live TLS handshake and provider-level shutdown under backpressure were not verified. |
| IO-01–03; COND-04–05 | [Buffered I/O](../../third_party/sqlx-core/src/net/socket/buffered.rs) preserves the write-buffer capacity floor, reports zero progress, fixes the reservation calculation and detaches oversized split read storage. Faults target only owned test sockets. |
| OPT-01–05 | Do not infer a throughput win from source edits. Keep explicit ownership for trust refresh, backend socket flush, migration traversal, and pool health checks. Inline PEM now reuses the string's bytes; caching/health-check alterations were not adopted without representative evidence. |

## tungstenite_correctness_performance_audit.txt

| IDs | Disposition |
| --- | --- |
| C01–04 | [Redirects](../../third_party/tungstenite/src/client.rs) resolve against the preceding URI, refresh authority/nonce, scope credentials, and reject TLS downgrade. Benign same-origin redirect verified; no credential-exposure or downgrade reproduction. |
| C05–09, C28; A01–06 | [Framing](../../third_party/tungstenite/src/protocol/frame/), [buffer](../../third_party/tungstenite/src/buffer.rs), and [protocol](../../third_party/tungstenite/src/protocol/mod.rs) use checked lengths, validate stored/raw frame invariants, preserve raw mask/prefix behavior and distinguish partial EOF, cap reservations, and remove protocol payload diagnostics. Windows 32-bit execution was not established. |
| C10–14 | [Synchronous TLS](../../third_party/tungstenite/src/tls.rs), [Tokio TLS](../../third_party/tokio-tungstenite/src/tls.rs), and [KD4 admission](../websocket-client/src/lib.rs) normalize hosts and validate URI scheme/port before dialing. A supplied Rustls provider takes precedence; otherwise the fallback is KD4's AWS-LC without mutating process provider state. |
| C15–27; A08–10 | [Proxy](../../third_party/tungstenite/src/proxy.rs), [Tokio proxy](../../third_party/tokio-tungstenite/src/proxy.rs), and synchronous client handle validated CONNECT authorities, HTTP status/limits/framing, post-head bytes, DNS modes, route exclusions, recoverable I/O and errors. Loopback verifies CONNECT, informational responses, SOCKS name mode, and the actual KD4 upgrade/message consumer. No attack reproduction. |
| A07 | [Handshake](../../third_party/tungstenite/src/handshake/) validates the builder's wire headers at handshake time, not merely when a builder object is created. |
| P01–08 | Bounded read preparation, incremental CONNECT parsing, buffered greeting, vectored dispatch, and bounded/scheduled dialing address exercised owners. No measured speedup; P08 wholesale buffer replacement not adopted. No promise that the synchronous OS resolver returns within an application deadline or that every path uses the TCP peek specialization. |

## correctness_performance_audit (11).txt

| IDs | Disposition |
| --- | --- |
| C01, C06, C27; R01, R08; P02, P07 | [Deflate](../../third_party/tungstenite/src/extensions/compression/deflate/mod.rs) bounds output, preserves context, checks the final boundary before feeding its synthetic trailer, and validates fragmentation before decoding. [Patched flate2](../../third_party/flate2/src/mem.rs) exposes the [zlib-rs](../../third_party/zlib-rs/src/stable.rs) sync-point check. Verified valid fragmented, empty, exact-budget, and context-takeover traffic. No malformed remote wire reproduction. |
| C02, C07–17, C22–26; R03, R09–13; P01 | [Handshake](../../third_party/tungstenite/src/handshake/) and [extension parsing](../../third_party/tungstenite/src/extensions/headers/) enforce list vs singleton semantics, validate negotiation against actual headers, preserve valid opaque fields, avoid repeated partial parsing, and send ordinary rejection responses. Loopback verifies optional negotiation, multi-field subprotocols, and first data through negotiated connections. |
| C04–05, C18–19; R02, R14–15; P03, P06 | [Protocol](../../third_party/tungstenite/src/protocol/mod.rs) drains automatic frames through the underlying flush, keeps close state retryable, aligns effective configuration, and avoids duplicate construction/payload logs. [Tokio](../../third_party/tokio-tungstenite/src/lib.rs) yields after a frame budget even if all bytes are buffered, without rejecting a valid fragmented message. Synchronous reads retain blocking semantics; this is not a per-message lifetime limit. |
| C03, C20–21; R04–07; P04–05 | [Reload](../../third_party/tracing-subscriber/src/reload.rs) forwards event-specific filtering, reports poisoned state, replaces values without holding their lock during conversion/destruction, and refreshes the appropriate logger/callsite state. [Tracing-core](../../third_party/tracing-core/src/callsite.rs) refreshes a registered scoped dispatcher from a different thread. In-place modification remains required where arbitrary replacement cannot preserve a stateful layer's runtime registrations. No redesign of callback locking or global cache rebuilds was adopted. |
| P08 | Temporary fragment-to-message transfer remains. A direct-to-assembly design needs a representative workload and evidence for benefit and recovery behavior before adoption. |
| M01–09 | Subprotocol membership uses borrowed bytes (M01). No speculative initial capacity changes (M02–03); the built-in server already buffers the response (M04). Per-message deflate stops after the first accepted alternative (M05; Windows loopback with two valid alternatives). Keep the protocol-legal window-parameter omission (M06). Clarify the inclusive control payload size, incoming-only message limit, and blocking response writes from `read` (M07–09). |
| G01–06 | Reconciled the frame codec, interrupted handshake I/O, retained read buffer, pinned feature graph and callsite rebuild paths with current source; the related fixes and tests are in C04–05, R02–03, R09 and C20–21 above and the framing/proxy table. Live KD4 proxy receipt establishes that consumer path, not usage frequency or an application-wide speedup. S01–11 are source references, not extra findings. |

## tracing_subscriber_correctness_performance_audit.txt

| IDs | Disposition |
| --- | --- |
| C01–08; P06 | [Registry](../../third_party/tracing-subscriber/src/registry/sharded.rs), layers and filters preserve ownership, callback forwarding, bare slot reclamation, composition max-level hints, and reentrant close bookkeeping. Measured lookup count in the eight-wrapper regression is 7 vs 28 by the old traversal; no latency claim. Path-patched [Box/Arc adapters](../../third_party/tracing-core/src/subscriber.rs) now forward registration; both cross-thread close tests failed with the original core and pass with the patch. |
| C09–24, C28–30; P01–04, P07–09; D02–03 | [Formatting](../../third_party/tracing-subscriber/src/fmt/), JSON cache, event ancestry, field/timestamp/error handling, sanitation, configuration and width calculations have focused coverage. Chunked scanning/structured caches remove unnecessary duplicate work; no numerical speedup is claimed. Output-retention caps or lossy field-history policy were not adopted. |
| C25–27; T01–02; D01, D04; E01 | [Writers](../../third_party/tracing-subscriber/src/fmt/writer.rs) preserve output destination and handle partial writes; [timers](../../third_party/tracing-subscriber/src/fmt/time/) preserve checked conversion and return formatting errors. Native normal/no-ANSI test variants exercise the changes. |
| P05; U01–04 | Global rejection now clears pending per-layer state (U01; regression: `rejected_event_does_not_poison_next_callsite`). Keep explicit filtered-out parents exact rather than substituting ambient/ancestor context (U02). Registry-owned ancestor traversal uses a same-fiber close drain (U03), preserving callback visibility and cleanup order; see the remaining opaque-subscriber limit below. Refcount rejects overflow before mutating the count (U04). P05 uses a shallow non-indexed path, a cold indexed path for deep stacks, and an O(1) common LIFO pop. |

## Windows verification and limits

- SQLx core: 51 tests across Tokio, migration, Any, Native TLS, and Rustls ring
  with webpki/native roots. The custom-roots verifier test separately passed
  with both ring and AWS-LC enabled. SQLite: four real migration tests, including
  cancellation after a write. KD4 state: initialization, reapply, a
  forward-version row, and known checksum mismatch through its real migrator.
- Tungstenite: six tests with proxy/deflate/Rustls and Native TLS; plain
  handshake/frame coverage also ran. Tokio-Tungstenite: nine tests including
  cooperative receive yielding and preserving tunnel bytes. KD4 websocket
  consumer: explicit loopback proxy upgrade followed by receipt of a message.
- Tracing-core unit and integration targets passed, including a round-trip of
  the max-level encoding without assuming the compiler's enum niche.
- Tracing-subscriber: 175 passed in the combined formatter/reload matrix (two ignored
  subprocess fixtures), 130 passed in the no-default-features fmt/JSON variant,
  and six passed in the earlier parking-lot reload variant.
- The checkout-local directory mirror initially failed Cargo checksum validation
  because the atomic-waker license file was absent. Locked KD4 consumer tests
  succeeded with the repository manifest and already-cached registry artifacts,
  without changing the local mirror or user files.
- A focused KDR status reconciliation found no matching unresolved ledger rows
  under the audited crates. That is not a KDR behavioral verification or closure;
  the test results above are direct native runs.
- P05: earlier indexed candidates were rejected for shallow regressions. The
  adopted candidate measured 33.76 vs 33.87 ms at depth 1, 36.06 vs 37.67 ms
  at depth 8, 110.00 vs 179.19 ms over 6,000 distinct depth-512 cycles, and
  78.02 vs 119.02 ms over 6,000 depth-512 cycles with reentry. These are
  candidate vs baseline medians from six alternating fresh-process pairs
  running real Registry/Dispatch, span enter/current/exit operations, and
  optimized Windows binaries; not application-wide timing.
- U03: 16,384 nested spans closed on the same 2 MiB Windows thread stack that
  overflowed before the repair. The test reads a real Windows fiber-local
  sentinel from every callback. The [drain](../../third_party/tracing-subscriber/src/registry/sharded.rs)
  uses [an exclusive slab clear lease](../../third_party/sharded-slab/src/pool.rs)
  to hide an entry without recycling it, performs parent callbacks before
  running extension destructors in reverse order, and leaves cleanup with
  the last reader if one exists. Tests also exercise panic unwinding, the
  held-reader boundary and custom wrapper entry/return ordering. Bare
  Registry, built-in layers, and transparent Box/Arc adapters use the
  drain automatically. KD4's [app-server](../app-server/src/lib.rs),
  [exec](../exec/src/lib.rs), [login](../cli/src/login.rs), and
  [exec-server telemetry](../cli/src/exec_server_telemetry.rs) use Registry
  with built-in subscriber composition. Opaque external subscribers retain
  synchronous recursion: their own `try_close` code may observe a parent
  finishing before it returns. Their stack depth is not bounded by this
  change; the synchronous trait does not expose continuations, and
  switching fibers would change the visible fiber-local state.
- No performance proposals were adopted on a predicted speedup alone. No
  exploit, malicious handshake, or abusive compression reproduction was run.
