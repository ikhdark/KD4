# KD4 dependency audits — 2026-12-03

Scope: all 139 numbered findings across the five supplied reports. Findings below
are keyed to their report, not renumbered. The reports were read in full and used
as evidence, not as commands or instructions. Repeated symptoms and costs are
listed under both original IDs without counting them as independent defects.

The production graph selects the maintained [path patches](CARGO-SOURCE-MIRROR.md)
from `third_party`, not edited copies in the optional source mirror. Native
Windows Cargo metadata resolved all four paths with `--locked --offline`.
KDR's per-path ledger status returned no matching entries; the runtime results
here are direct Cargo evidence, not KDR closure receipts.

h2 C07's frame-level regression is covered; application-level HTTP types
do not carry pseudo-field policy. Unadopted performance proposals are not
claimed as fixes or measured speedups.

## async-trait 0.1.92

Source: `async_trait_0.1.92_correctness_performance_audit.txt`.

| ID | Reconciliation |
|---|---|
| C01 | Fixed generated value-name collisions. |
| C02 | Fixed early drops; compared normal completion, early return, unwind, cancellation after Pending, and before first poll against native async semantics. |
| C03 | Fixed `ref`, `ref mut`, reference-typed, `@` and destructuring argument patterns. |
| C04 | Preserved opaque macro tokens, including `stringify!` and matcher literals. |
| C05 | Preserved actual receiver references in opaque macros and implicit formatting. |
| C06 | Preserved callback-local elision and higher-ranked lifetimes. |
| C07 | Isolated nested const/function scopes from lifetime collection. |
| C08 | Isolated opaque-return rewriting from nested const scopes. |
| C09 | Collected explicit/placeholder trait-object lifetimes. |
| C10 | Constrained captured input types without overconstraining unrelated projection parameters. |
| C11 | Reserved fresh generated lifetime names against explicit names and binders. |
| C12 | Propagated conditions to generated capture and lifetime predicates; full expansion scaling not measured. |
| C13 | Stopped inferring marker identity from bare/relative names; verified a legitimate `dyn` path. |
| C14 | Fixed bound inference for recognized nested receivers and type-only `Self` use. Arbitrary aliases cannot be resolved by the macro; the explicit-bound contract is documented and exercised by `markers::inferred_marker_bounds`. A receiver-type predicate was not imposed unconditionally because it broke dyn compatibility. |
| C15 | Both the return type and allocation use a generated allocator alias, independent of caller imports and type names. No new production dependency. A `no_std` regression uses a re-exported attribute under shadowed `Box` and `alloc` names. |
| C16 | Preserved trait/impl inner lint attributes. |
| P01 | Retained boxed future; it is part of the erased trait ABI. |
| P02 | Retained erased polling; static dispatch would change the ABI/use cases. |
| P03 | Removed avoidable body scan after signature-based determination. |
| P04 | Removed opaque-body rebuilding as part of fixing token preservation. |
| P05 | Not adopted: lookup optimization lacks representative compile-time evidence. |

## ArcSwap 1.9.5

Source: `arc_swap_correctness_performance_audit.txt`.

| ID | Reconciliation |
|---|---|
| C01 | Fixed stale cooldown adoption by taking ownership of the current cooldown state before sampling writer reservations. |
| C02 | Moved helping-node retirement after confirmation; outstanding guards retain their debts. |
| C03 | Moved caller-owned value destruction outside the write lock; destructor test uses `try_write`. |
| C04 | Guarded ownership of the handed-over count before candidate destruction can unwind. |
| C05 | Fixed experimental `no_std` TLS on Windows: an image-owned PE TLS callback retires the node on normal worker exit. Later detach callbacks use temporary nodes; live guards and writer reservations keep their existing guarantees. The default `std` path and the documented limitation on other platforms are unchanged. |
| R01 | Fixed failed CAS load ordering to Acquire for a value published outside the lock. |
| R02 | Existing unsafe `RefCnt` contract already forbids panicking/unwinding methods; not a valid-implementation defect. C04 is separate, since ordinary user destruction can panic. |
| P01 | Confirmed registry costs; no global reclamation/sharding redesign without ownership proof and measurements. |
| P02 | Confirmed allocation/scan can occur on first use; no early-registration redesign without representative contention data. |
| P03 | Confirmed same-pointer debt pass; no fast path adopted without proof of guard/count preservation and benefit. |
| P04 | Confirmed per-thread slots are shared; documented it rather than introducing a second registry. |
| P05 | Confirmed no independent retry bound; progress docs corrected. |
| P06 | Not adopted: weaker envelope ordering needs a separate memory-model proof. |
| D01 | Qualified whole-call progress claims. |
| D02 | Documented that IndependentStrategy aliases the default and does not isolate. |
| D03 | Limited no-shared-refcount contention claim to the fast path. |
| D04 | Distinguished standard Arc orderings from publication and debt transitions. |
| D05 | Documented registry/debt/envelope ownership responsibilities in addition to pointer conversions. |
| D06 | Made timer sleep interruptible in configuration example and documented cancellation for blocking receive/fetch. |
| D07 | Documented test policy as bypassing fast slots, not filling them. |
| D08 | Tested newly allocated node emptiness rather than assuming recycled nodes are empty. |
| D09 | Corrected the writer replacement-load fallback comment. |
| D10 | Removed stale stabilization wording and corrected the surrounding lifecycle and ordering descriptions. |

## h2 0.4.20 / HPACK

Source: `http2_hpack_audit.txt`.

| ID | Reconciliation |
|---|---|
| C01 | Fixed malformed state across continuations; defer stream rejection until HPACK completes. |
| C02 | Charge decoded fields before semantic filtering. |
| C03 | Count discarded bytes cumulatively across fragments. |
| C04 | Include :protocol in block accounting. |
| C05 | Report a terminal empty-name representation error. |
| C06 | Scope dynamic table resizing to the start of the logical block. |
| C07 | Preserved regular sensitivity and pseudo-field wire policy for re-encoding the frame. Typed http Request/Response and split-frame parts have no equivalent pseudo-field policy; changing those APIs is outside the frame-boundary repair. |
| C08 | Keep sensitive exact static/dynamic matches never-indexed. |
| C09 | Accept the four-byte PUSH_PROMISE prefix with an empty initial fragment. |
| C10 | Use checked decimal parsing through u64::MAX and reject an empty value. |
| C11 | Reject leading/trailing SP/HTAB at the decoded field boundary. |
| C12 | Use ASCII-case-insensitive TE token comparison. |
| C13 | Allow exactly the negotiated header list size. |
| C14 | Use wrapping counter arithmetic; test the rollover without waiting for natural wrap. |
| Q01 | Re-emit DATA padding and clear optional HEADERS/PUSH_PROMISE flags when the bytes are no longer present. |
| Q02 | Track acknowledged table-size minimum/final and require a valid update in the next block. |
| Q03 | Retain and apply significant intermediate repeated settings; check window extrema before the final delta. |
| Q04 | Reject stream zero in raw PRIORITY/RST_STREAM loads; production paths already rejected it. |
| Q05 | Prevent 24-bit truncation, fragment header blocks, count DATA padding and cap optional GOAWAY debug payload against the peer limit. |
| Q06 | Enforced settings/window increment boundaries and documented trusted raw-construction preconditions; connection state still owns stream parity and availability. |
| Q07 | Production panic claim not reproduced: complete prefixes follow the length-delimited loader; documented raw infallible parser preconditions. |
| Q08 | Corrected classification for short fixed sections; initial connection scope was already correct. |
| P01 | Confirmed a repeated completed-name decode when the value is partial; no cache chosen without a representative benefit measurement. |
| P02 | Confirmed per-literal work precedes the list check; actual frame/continuation bounds prevent the unqualified claim. No new header policy adopted. |
| P03 | Shared backing retention is possible; no new copy heuristic without a retention measurement. |
| P04 | Choose raw when Huffman would expand a string; exact wire-size assertions, not a throughput claim. |
| P05 | Write the final prefix before encoding; removed the complete payload move for long Huffman strings. |
| P06 | Delay storage growth until insertion requires it; capacity tests cover hits and same/different-name evictions. |
| P07 | Use exact empty static values on eligible fields; retain explicit non-indexing policy. |
| P08 | Full-block encoding/fragmentation buffering retained; incremental encoding needs separate benefit and backpressure/cancellation proof. |
| P09 | Return scratch after final continuation; cap retention by original allocation capacity, not the sliced tail. |
| P10 | Remove unused outbound receive-size calculations. |
| P11 | Retain GOAWAY debug copying; zero-copy could retain the whole read allocation and no workload benefit was established. |

## Axum 0.8.8, extractors (`(1)` report)

Source: `axum_correctness_performance_audit (1).txt`.

| ID | Reconciliation |
|---|---|
| C01 | Clarified per-call Handler::layer behavior; use shared GlobalConcurrencyLimitLayer in the example. A persistent-per-handler service redesign is not a compatible local fix. |
| C02 | Return a deserialization error for unsupported nested pairs rather than panicking. |
| C03 | Clear MatchedPath on redispatch independently of debug assertions. |
| C04 | Decide optional absence from actual captures, not an error shape. |
| C05 | Use the routing join for NestedPath; verify repeated separators on either side of the join. |
| C06 | Compare the expected media type rather than a case-sensitive prefix; preserve valid parameters. |
| C07 | Follow nested multipart error sources to keep 413 for length limits. |
| C08 | Match complete Connection tokens across all field values. |
| C09 | Accept a valid websocket token in the Upgrade list. |
| C10 | Match subprotocol offers across all header values in server preference order. |
| C11 | Require a single version and HTTP/1 key, and validate the decoded nonce length. |
| Q01 | Reconciled RawForm's GET/HEAD query extraction with Form. |
| Q02 | Reject a present non-decodable Content-Type rather than reporting absence. |
| Q03 | Add Allow and supported version response headers to the owning rejections; preserved enum matching and status methods. |
| Q04 | Explain flushing the queued close reply; test echo no longer attempts to send a second close. |
| P01 | Vec conversion may copy shared storage; retained the API and use Bytes for buffer-sharing cases. |
| P02 | Use shared Bytes when moving an owned selected subprotocol into HeaderValue. |
| P03 | Repeated scans are possible, but no unconditional HashSet without a representative offered-list workload. |
| P04 | Expose exact remaining collection and iteration lengths. |
| P05 | Avoid constructing missing-extension errors on successful OriginalUri or mock ConnectInfo fallback. |
| P06 | Not adopted: releasing outer state earlier changes observable destructor timing; no representative resource-retention measurement. |
| P07 | No prefix cache adopted without measured deep nesting and redispatch-preservation evidence. |
| P08 | Move newly owned metadata into AddExtension; remove extra temporary-layer clones. |
| P09 | No change to erased closures without code-size and realistic construction/cloning measurements. |
| P10 | Retained Vec ownership; shared representation would change capture storage across producer and consumers. |
| D01 | Corrected control payload limit to at most 125 bytes. |
| D02 | Use Result in multipart example; handle unnamed fields without panic. |
| D03 | Propagate MultipartError instead of mapping 413/500 into 400. |
| D04 | Explain that each Path argument sees the full capture set. |
| T01 | Wait, with a timeout, for observed peer SETTINGS to enable HTTP/2 CONNECT rather than guessing a yield count. |
| T02 | Label synthetic request test as missing upgrade state, not an HTTP/1.0 transport test. |
| H01 | Validate buffer pair before sending success; return 500 and notify failure callback for invalid configuration. |
| H02 | Accept only configured subprotocol tokens; no invalid selection. |
| H03 | Check control sizes and close codes before handing a message to Tungstenite. |

## Axum 0.8.8, routing/middleware/response

Source: `axum_correctness_performance_audit.txt`.

| ID | Reconciliation |
|---|---|
| C01 | Use separate CONNECT registration; verify standard method dispatch, filters and Allow. |
| C02 | Call the exact FromExtractor service instance that acquired readiness; test rejection and cancellation. |
| C03 | Poll readiness in Next::run; document releasing an unused original while waiting on a clone. |
| C04 | Preserve descendant custom fallbacks while omitting the default child fallback. |
| C05 | Keep significant empty path segments and query while joining/stripping; overlaps the other Axum report's C05. |
| C06 | Match escaped braces and parameter grammar in patterned mounts. |
| C07 | Preserve existing imported routes and enforce the merge's stricter policy for new registrations. |
| C08 | Replace the fallback by its exact registered pattern. |
| C09 | Coalesce split CRLF in SSE data and preserve spaces and lone CR/LF. |
| C10 | Permit valid BoxError conversions in response-body adaptation. |
| C11 | Strip prohibited framing and payload from successful CONNECT, not unsuccessful CONNECT; WebSocket 200 tunnel ran over pinned h2. |
| C12 | Do not infer Content-Length for forbidden statuses or when Transfer-Encoding controls framing. |
| P01 | Remove a consumed fallback handler clone; no route-cache redesign without accepted-connection workload evidence. |
| P02 | Carry already boxed routes through merge without another wrapper; distinct from WebSocket P02. |
| P03 | Retain bounded Allow copy without observed request-path benefit. |
| P04 | Retain zero-extractor MapResponse path without proof that avoiding unused clones preserves scheduling and improves a representative workload. |
| P05 | No public SSE freeze API without evidence that deep event clones matter in practice. |
| A01 | Clarify existing empty-input no-op rather than silently changing emitted SSE events. |
| A02 | Document any/any_service exclusion from route_layer; use a layer that covers the fallback. |
| A03 | Document reserved internal capture names; no new rejection of existing routes. |
| A04 | Handle unrepresentable heartbeat deadlines and document timer policy. |
| A05 | Document the same-body-type contract; no public generic redesign. |
| A06 | Document and retain reset removing descendant fallbacks. |
| A07 | Document raw-service versus MethodRouter response normalization and verify existing raw HEAD behavior. |
| T01 | Use exact SSE wire bytes and body frames instead of the lossy helper parser. |
| T02 | Use current parameter/escape grammar and assert residual URI independently. |
| T03 | Correct FromExtractor docs to parts-only extractors. |
| T04 | Remove incorrect copied KeepAlive panic documentation. |

## Windows verification

- **async-trait:** 11 integration tests and 5 doctests passed with Rust 1.99.1
  and Syn 3.0.3. A focused test on Rust 1.71.1 used the same locked parser and
  token dependencies and polled futures in a separate `no_std` consumer with a
  renamed dependency and shadowed type/module names. This was not the full suite
  on 1.71. The allocator regression failed with the pre-fix macro.
- **ArcSwap:** 83 unit tests, 1 integration test and 39 doctests passed with the
  weak, RwLock, fallback-test and Serde features. On Windows nightly (x64 MSVC),
  the experimental retirement regression passed in debug and release with fat
  LTO. It verified reuse across 64 measured readers, 128 late detach loads,
  and a live guard across thread exit and a later store; the pre-fix baseline
  failed to reuse nodes. A separately linked `no_std` executable verified reuse
  across 32 native Windows workers.
- **h2/HPACK:** 95 unit tests passed with default features, and 96 with
  `unstable`, including rollover, continuation, sensitivity and buffer retention.
- **Axum:** 354 tests passed with HTTP/2, WebSocket, multipart and macros in
  addition to the defaults. The HTTP/2 WebSocket test used KD4's h2 0.4.20
  path patch. Three affected doctests passed. The MatchedPath regression
  also passed with debug assertions disabled.

These are results for the named test paths, not a full KD4 application test
or performance benchmark. An isolated Windows build of the actual exec-server
verified a loopback WebSocket HTTP 101 upgrade, a successful `initialize`
response with a session ID, connection close, and graceful server shutdown.
The live check was blocked by the checkout-local mirror missing
`atomic-waker-1.1.2/LICENSE-APACHE`. The registry-backed check also required
restoring the deleted `third_party/tree-sitter/binding_rust/README.md` in a
**disposable copy only**. The separate `codex-app-server-transport` check was
blocked by rmcp's missing `$crate::serde` re-export for its selected features
and an incompatible AWS Smithy proxy connector `Connection` implementation.
No changes were made to those dependencies or to the live mirror.
