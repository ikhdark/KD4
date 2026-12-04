# Dependency audit disposition — December 3, 2026

The five supplied reports were read in full. They describe registry snapshots,
not instructions to execute. KD4 uses same-version path patches; see
[Cargo source provenance](CARGO-SOURCE-MIRROR.md). The local checksummed mirror
was not edited. Findings below use the report IDs (not the severity labels).

## ArrayVec 0.7.8

| IDs | Disposition |
| --- | --- |
| S1 | Only the live interval is borrowed by `IntoIter` views, clone, and debug. Normal, mixed, exhausted, owned, borrowed, and zero-sized cases were exercised. Miri was not installed. |
| C1, C3 | Borsh compiles without `std`; wire length is converted with a checked conversion before reading payload. Large wire lengths were tested on x64; there is no 16-bit Windows target in this environment. |
| C2 | Drain drops remaining elements and restores the tail during unwinding. The regression fails against the original source and passes with the fix. |
| C4 | Serde checks for overflow in the capacity error. Normal oversized input was tested; the maximum 16-/32-bit capacity path was source-reviewed. |
| C5 | Drain rejects overflow before changing vector state. The x64 test covers both bound forms and preservation; maximum-capacity x86 was not run. |
| C6 | The constructor validates capacity before suppressing the source array's destructor. Supported conversions passed; testing billions of logical drops is not part of the runtime suite. |
| P1 | An oversized Borsh length is rejected before the first element decoder; the test also checks that payload bytes remain unread. |
| P2 | The in-place string decoder was tried and not retained. It did not materially shrink the optimized large-capacity Windows stack frame and had regressions in short/empty `borsh/std` cases across variants. Current code keeps the original storage strategy with the length and feature fixes. |
| P3 | Borsh's fixed-array hook batches byte reads into at most 256 elements per request without heap allocation. Other types fall back to their element decoders. Verified buffered, unbuffered, and memory readers, trailing bytes, truncation, and minimum Borsh version 1.2.0. |
| P4 | Serde rejects oversized bytes by length before UTF-8 validation; short invalid UTF-8 still reports invalid data. |
| D1–D3 | Documented validity requirements, clarified optional dependency MSRVs, and replaced the post-1.51 API in the spare-capacity example. |

Windows x64 Rust 1.100.1: all features, no-default-features Borsh/Serde/Zeroize,
base no-default-features, and Borsh 1.2.0 regressions. In the paired optimized
measurement on the final source (eight pairs, Borsh 1.8.1), an 8192-byte
vector changed from about 1,016 to 436 ns in memory, 56.5 to 8.25 µs
buffered, and 11.1 ms to 91.7 µs unbuffered. Rejecting 1 MiB of valid
oversized Serde byte input changed from 32.5 to 0.191 µs. The valid
8-byte case and the in-memory vector had overlapping timing ranges.
These are fixture timings, not whole-KD4 measurements.

## Allocator API2 0.2.21

| IDs | Disposition |
| --- | --- |
| C01–C03 | Evaluate range bounds once, validate insert before forming a pointer, and fill splice holes with raw writes before restoring the tail on unwind. |
| C04–C06 | Empty boxes do not deallocate non-allocations; box allocations are released on destructor panic; shrink-to-zero releases the live allocation. |
| C07, C08 | Documented the allocator lifetime requirements of pointer-only `Box::into_raw`. `Vec::into_raw_parts` now requires `A: Copy`; owning allocators use `into_raw_parts_with_alloc`. |
| C09–C11 | Validate flattening before transferring ownership, infer the allocator in the list macro, and make unsizing resolve through the exporting crate. |
| C12–C15 | Fixed overlapping C-string configuration, OOM-dependent declarations, Serde feature forwarding, and unsized Box serialization. |
| D01–D03 | Removed the unsupported C pointer ABI guarantee, documented raw-parts preconditions, and fixed doctests to exercise this crate. |
| P01 | Kept requested-capacity behavior. Using allocator-reported excess lacks measured preservation of layout/boxing contracts; documentation now matches the behavior. |
| P02–P04 | No-op shrink avoids allocator calls, speculative Serde reserve is byte-bounded, and vectored box I/O forwards to the underlying reader/writer. Verified allocation/request and dispatch counts, not elapsed time. |
| P05–P09 | No measured, compatible implementation adopted for in-place consuming collect, copy/clone specialization, erased iterator consuming calls, zero-byte allocation specialization, or allocator-aware splice scratch storage. Documented the clone and splice behavior where relevant. |

Windows x64: 14 unit tests and 150 doctests with `serde,fresh-rust`; also
checked no-default features, the `alloc,fresh-rust,serde` combination, three
`no_global_oom_handling` combinations, allocator alias/re-export at runtime,
and that Serde's `std` feature is not selected by the `alloc`-only graph.
The Rust 1.63 compiler, a target without `std`, and Miri were not available.

## Allocative 0.3.6

| IDs | Disposition |
| --- | --- |
| A01, A09, B01, C04 | Read each available DashMap/DashSet shard once and account for the shard array and table under that guard. Locked shards produce a partial-profile warning rather than blocking. Callbacks still must not acquire a blocking write on the same shard or create cross-lock cycles. A map-wide atomic snapshot and opaque hasher heap are not part of the contract. |
| A02–A06 | Traverse manual/no-drop callbacks, model unique heap payloads, account nested pointer slots, separate mixed ownership at one path, and check unsigned arithmetic. |
| A07–A10 | Encode reserved folded labels, show opaque anyhow allocations, and handle poisoned Shared inspection under unwind. Recovering an upstream panic in a `panic=abort` build is not supported. |
| A11–A14 | Goldens check warnings, CompactString fixtures check target layout, SVGs are generated only for regeneration (including empty output), and deep tree processing uses iterative worklists. |
| B02–B05 | Document and warn about inaccessible backing storage: Shared metadata and pending state, Bump metadata/typed contents at the supported API floor, CompactString's private 32-bit capacity header, and AtomicWaker internals. Do not guess layout sizes. |
| B06–B08 | Document shared identities within one live profiling session, deduplicate identical nonzero-sized global registrations, and serialize an explicit unnamed root for its own bytes. |
| B09–B12 | Check precomputed key hashes, export the finish type, accept borrowed shared futures, and provide checked capacity/size APIs. |
| C01–C03, C06 | Reuse traversal state, write directly without the intermediate tree, reuse shared traversal frames, and expose borrowed warnings. |
| C05 | No new stable type-name key cache adopted; stable const `type_name` was unavailable. The existing nightly specialization is retained. |

Windows x64 locked/offline all-features: 98 unit tests and 9 doctests (3
pre-existing ignored examples). Under a held shard guard, the original
disposable child timed out at 2 seconds, while the corrected child returned
with the expected warning. Sparse profiling (256 shards/16 entries) was
16.3 → 4.5 µs per check in seven interleaved pairs; populated results
overlapped. Five paired release runs also measured the deep writer at
1.22 ms → 34.5 µs and the wide writer at 1.16 ms → 0.69 ms; each reduced
allocator calls. x86-specific layout behavior was not run.

## Anyhow 1.0.105

| IDs | Disposition |
| --- | --- |
| C01–C03 | Owned downcast still cleans up the inner chain if a context destructor unwinds; a disappearing backtrace provider yields the disabled trace; the build probe uses the actual unstable-feature restrictions, including `RUSTC_BOOTSTRAP=-1`. |
| C04 | Documented when comparison diagnostics borrow and the supported parenthesized and explicit-message forms for packed fields. Implicit copying would break valid non-`Copy` operand comparisons. |
| C05, P01 | Resolve a snapshot on first exact length or reverse query and consume that same snapshot in either direction. Stateful source, reverse/clone, lifetime covariance, and exact source-call counts are covered. Forward iteration stays lazy. |
| C06 | Numbered multiline continuation width expands at six or more digits. |
| R01 | Iterative processing for owned context links in drop, downcast, backtrace lookup, and nightly provider forwarding. Alternate Debug keeps its nested structure through 64 context layers; with the approved compatibility change, longer chains show the outer context, omission count, and innermost error. The 16,384-context teardown, Debug, and provider regressions passed on 256 KiB thread stacks. Anyhow cannot bound arbitrary third-party callback implementations. |
| R02 | Detect repeated source references while following links, without speculative calls to stateful sources. Exact-size, reverse, forward, and formatted cases stop on detected cycles; a cycle has no reliable root cause. |
| P02, P03 | Reject oversized diagnostic fragments before scanning them; explicit-message macro calls go directly to the fallback. Valid diagnostic and macro forms pass. Eight interleaved 500-call front-end samples had medians 0.556 s → 0.299 s, with overlapping ranges. |
| D01, D02, L01 | Clarified boxing/relocation, nested backtraces, the inert legacy feature, and static trait dispatch in generic macros. |
| L02–L05 | Documented or retained costs, not new unconditional bugs: buffering required for reverse/exact state, temporary formatting text, boxing and lookup representation, and generic provider forwarding. No unmeasured redesign was adopted. |

Windows stable library/integration/doctests, no-default-features library
tests, nightly provider/chain/downcast tests, and a forced-stable build and
run using nightly rustc and stable Cargo all passed.

## Anstream 1.0.0

| IDs | Disposition |
| --- | --- |
| C01–C04 | Commit stream state only for accepted bytes; roll back on zero progress and preserve pending UTF-8 and deferred errors over retry and flush. |
| C05–C08 | Keep escape/parser state across chunk boundaries, redispatch malformed UTF-8 lookahead, and format stripped text as one value for width and precision. |
| C09–C14 | Parse SGR operands by arity; handle underline variants, selective resets, and both RGB layouts; ignore private/intermediate sequences. |
| C15–C17 | Honor forced ANSI on redirected output; detect and enable VT on the actual output-screen handle, not console input or the other output stream. Native tests also exercised Wincon with VT disabled. |
| C18 | Ordinary printing tolerates a closed pipe. Stable Rust output capture can still fall through to the standard library and panic on a closed pipe; this limitation is documented and was reproduced before and after. |
| C19–C21 | Borrowed writers and lock guards compile, exported macros are hygienic, and doctests no longer import the post-1.66 `IsTerminal` API. Windows' sealed `RawStream` no longer implies the foreign `WinconStream` bound; no KD4 user of that implication was found. |
| P01–P04 | Skip unused OSC allocation, grow scratch on actual output, reuse effect scratch, and coalesce identical effective console colors without merging public style runs. |
| P06, P07, P09 | Bound replayed work on short writes; avoid allocation on entirely stripped output; reuse storage when returning owned UTF-8. |
| P05, P08, P10 | Kept zero-copy spans, correct first-nonempty vectored fallback, and live color policy; no representative measurement justified new intermediate copies, vectored specializations, or global caches. |

Windows native MSVC/LLD: default and all features each passed 41 unit and
11 doc tests; Wincon-only passed 40+4, auto-only 33+11, and no-default 32+4.
The exact-source lab removed unused offline dev dependencies; production
dependencies retained the audited options. Resource-count comparisons
observed 19 → 0 allocations for a discarded 1 MiB OSC sequence,
2,000 → 0 scratch allocations for the effects workload, and 2,000 → 10
raw writes for equal effective colors, retaining all 2,000 public style
runs. Rust 1.66 and a pre-VT Windows host were unavailable.

## Workspace and downstream checks

A Windows process ran the actual `clap_builder` error path through anstream
with ANSI forced and disabled on redirected stderr, opened a ConPTY and
observed the portable-pty Anyhow error for taking its writer twice, profiled
a starlark_map with Allocative, exercised insert/remove/shrink with both
hashbrown versions and Allocator API2, and checked BLAKE3's ArrayVec-backed
hex conversion. These passed using the registry with the KD4 path patches.
The same mirror-backed build stopped at a pre-existing missing
`arrayref-0.3.9/LICENSE` file. The mirror was left unchanged; the downstream
smoke test is not proof of a complete offline KD4 build.

Separately, `cargo metadata --locked --offline --format-version 1
--filter-platform x86_64-pc-windows-msvc` passed in the live KD4 workspace.
The decoded graph selected exactly one copy of each of the five
dependencies at its original version, all from the expected local path.
KDR's verification planner reported no registered behavioral rule for
the sampled new ArrayVec source; no KDR fix-ledger closure is claimed.

Allocative's published archive omits the license files referred to in its
source headers. The local copies are from
[the upstream license files at c256f0bb](https://github.com/facebookexperimental/allocative/tree/c256f0bb074252ded51614aaa73a9a41cb38a2a4).
