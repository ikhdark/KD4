# December 3 dependency audit: search, allocation accounting, and terminal output

This record tracks the five supplied reports against the locked KD4 sources.
The reports describe observations and proposals, not changes to KD4 policy.
IDs below are local to their report. Multiple IDs may describe the same defect.
See the [Cargo source guide](CARGO-SOURCE-MIRROR.md#search-allocation-profiling-and-terminal-path-patches) for package provenance.

| Full input report | Lines read | SHA-256 |
| --- | ---: | --- |
| `aho_corasick_correctness_performance_audit.txt` | 1031 | `5cb8d64eb288a050f0ae2acfd5e633b52e339fc279bd0711198c1ef6704fd766` |
| `aho_corasick_correctness_performance_review.txt` | 1181 | `5f283ebb514ff69731f44dd9c81684659cad671ee3b3d682da386ce01cfb647b` |
| `allocative_correctness_performance_audit.txt` | 1029 | `8fdd7db07f9785fda46f6b0c93583040f4c104fa0ce2c781c5763638fd31e744` |
| `allocative_std_correctness_performance_review.txt` | 1049 | `64ab0de0b5070fdeee0d10f1e7011cd7097033f1aca52503f4813f8386d7a669` |
| `anstyle_correctness_performance_review (1).txt` | 861 | `25b8da155b788aa5346d39601fb86f78abf8efe37b56d85a3abbfd8037f1d46b` |

## Aho-Corasick correctness/performance audit

| IDs | Disposition |
| --- | --- |
| C01, C02, C03 | Anchored overlap now filters inherited matches at every output offset, low-level overlap rejects leftmost automata, and high-level `is_match` checks the configured start kind. |
| C04, C05 | Half-open span membership; one `AsRef` conversion. |
| C06, P04, P05, O01–O03 | Checked stream offsets; scan each read before refilling, compact only when full, use fixed storage for offset-only results, and dispatch/feed prefiltered blocks without skipping unfinished matches. Replacement keeps the bytes it needs for callbacks. |
| C07, C08, C10 | Checked DFA arithmetic and allocation size; dead is not a start; corrected 16-bit cast. The hypothetical 16-bit branch is source-checked only. |
| C09 | The default graph's Rust floor is now 1.61 for the locked memchr. Optional logging resolves log 0.4.35 (Rust 1.71); the minimum compilers were not executed. |
| P01, P02, O06 | Linear permutation inverse; reuse already-resolved DFA failure rows and update explicit byte classes. |
| P03, O07, S01 | Group duplicates directly and share output inheritance across the three backends. Direct outputs are constant-time; arbitrary inherited-output indexing uses logarithmic jumps. |
| P06, P07, O05 | Cache a rare hit across nested forward windows; retain allowed byte fallback when packed is absent, and prepare only eligible strategies. |
| P08, O08 | Automatic DFA state table bounded to 16 MiB, forced DFA unchanged. Anchored-only constructors do not build/retain an unused prefilter. |
| O04 | Exhausted ordinary, overlapping, packed, and streaming iterators no longer repeat work. |
| D01 | Compile and test both FST adapters; filter anchored suffix outputs by consumed key length. |
| R1–R6 | Regressions exercise the report's span boundary, anchored overlap, direct overlap validation, start-kind validation, changing AsRef result, and dead-state classification cases. |

## Aho-Corasick correctness/performance review

| IDs | Disposition |
| --- | --- |
| C01, C02 | Correct leftmost commitment for empty patterns and emit each empty occurrence once. |
| C03–C07 | Same as audit C01–C03, C07 and C06, respectively. |
| C08, C09 | Require adjacency in debug ranges; count trie depth from the root. |
| P01–P05, P13 | Fix duplicate append/lookup and inherited-output storage, reuse DFA failure rows, cap automatic DFA tables, and use dense queue membership. |
| P06, D6 | When repeated lookahead accumulates, leftmost iteration switches automatically from the existing forward search to a reverse automaton. Each reverse tile determines all start-offset winners using at most one right halo of the maximum pattern length. Short or equal-length dictionaries do not build the reverse machine; a reverse state limit falls back to the old implementation. Single search and early-return semantics are unchanged. |
| P07–P10 | Automatic Teddy bounds pattern bytes, compares long suffixes first, distributes distinct prefix groups, enforces ARM limits, and rejects predictable failures before cloning or hashing. Forced modes keep the stated selection semantics and can still have worst cases. |
| P11, P12, D5 | Terminate exhausted iterators and use block-based streaming with fixed offsets-only storage and safe prefiltering. |
| L01–L03 | Reject unsupported forced Fat on ARM, fix x86 per-byte shifts, and reset all packed pattern accounting. |
| L04 | Same as audit D01. |
| L05–L07 | Correct doctest capability conditions, eliminate the SSE4.1-only intrinsic from SSSE3 tests, and use the implementation's endian guard in NEON tests. |
| L08 | Odd-base rolling hash preserves early-byte participation; does not imply a collision-free forced matcher. |
| D1–D4 | Fix packed safety/length contracts; share DFA output storage and use byte classes. The memory-usage example checks representation tradeoffs, not exact platform byte constants. |

## Allocative correctness/performance audit

| IDs | Disposition |
| --- | --- |
| C01–C04 | Test exact leaf specialization with custom owners; separate inline/unique attribution, document and check allocation slots, include nested pointer slots. |
| C05, C06, Q02 | Unsigned accounting, checked products/additions and capacity checks; fallible measurement and graph APIs report overflow. |
| C07–C10 | Escape folded frame names injectively, validate a precomputed Key hash, emit root-local bytes, and validate individual occurrences before aggregation. |
| C11, C12 | Name the public output type and compare full global-root snapshot lines. |
| P01–P05 | Reuse paths and shared traversal state; convert, merge, clone, write, and drop graphs iteratively; serialize from the arena without a second sorted tree; no per-node child-vector copy on size finalization. |
| P06, P07, Q05–Q08 | Borrow warning text; render SVG only on regeneration, handle empty graphs, require exact enable value, use memory labels, and preserve/validate diagnostics. |
| Q01, Q03, Q04 | Raw shared-address stability remains a documented snapshot precondition. Deduplicate exact nonzero-sized roots; ZST identity is not inferred from a pointer. Stable type-name hash caching remains an unmeasured proposal. |
| Secondary A–H | Correct shared traversal docs/examples; distinguish illustrative SVGs; detect snapshot-name collision; release the registry lock before callbacks; trace adapter consumers; support unsized unique totals; document snapshot consistency limits. |

## Allocative std implementation review

| IDs | Disposition |
| --- | --- |
| C01, C02 | Detect whether the nightly never type is distinct before adding an impl; gate atomic types by supported widths. |
| C03–C05 | Account for collection backing storage separately; include modeled hash capacity/control bytes and visible BTree slots. Std does not expose exact backing layout. Public visitor helpers count an `Allocative` custom hasher without imposing a bound on existing generic containers. |
| C06, C07 | Account for borrowed handles without visiting borrowed pointees; inspect allocating elements regardless of destructor presence. |
| C08, P04, A03 | Tracked weak types retain modeled layout without a strong owner and deduplicate before upgrade. Stock expired Weak cannot recover layout using the public std API and yields an incomplete measurement. Static Arc backing is modeled storage, not proof of heap allocation. |
| C09, A01 | Visit a recovered poison guard without clearing poison; report busy locks, outstanding borrows, and unavailable OnceLock content without blocking. |
| C10, A02 | Template snapshots from runtime type labels and layouts; preserve array/slice identity. |
| P01, P02, P06 | Aggregate exact leaf elements, skip scanning leaf-only hash entry slots, and avoid a heap path for zero-capacity Strings. Hash entries with owned contents still take the std iterator's O(capacity) path. |
| P03, P05 | Retain guards through borrowed traversal to preserve validity. Iterative graph processing does not make synchronous ownership callbacks stack-independent; this remains an API constraint. |
| G01–G06 | Add missing primitive, DST, reference, tuple, and pointer cases. Tuple and pointer arities are 0–12; the pointer impls cover safe/unsafe Rust and C ABIs. Also wire the existing ThreadId adapter into the std module. |

## Anstyle query and Wincon review

| IDs | Disposition |
| --- | --- |
| C01–C04, K01, K02 | Preserve write progress and untouched attributes, use plain I/O for uncolored redirected writes, attempt restoration on every transaction path, serialize legacy console style changes, and query the current handle/color each time. ANSI cannot reconstruct arbitrary earlier styles; external writers and failed restoration remain outside this guarantee. |
| C05, K05, P03 | Enable processed-output and VT bits without disturbing other flags; no mode write if unnecessary. Add destination-specific operation and preserve aggregate behavior for callers that need it. Reject console input handles without changing their mode. |
| C06 | Handle borrowed erased writers as well as owned writers. |
| K03 | Treat empty values as absent; keep literal zero for explicit disabling in the linked consumer. |
| K04 | Document windows-sys 0.60.2 for Rust 1.66; both permitted Windows dependency versions ran on KD4's Rust. Rust 1.66 itself was not installed. |
| P01, P02 | Skip redundant changes and empty transactions. Nonempty calls stay separate to preserve Write progress and restoration; no batching or throughput claim. |

## Observed Windows checks

- Aho-Corasick: 4 focused regressions failed on upstream and passed with the fix;
  201 all-feature and 170 no-default-feature unit tests passed, 102 doctests
  passed (5 ignored), and a release-mode stream-offset boundary test passed.
  Packed tests also ran with SSSE3 enabled and SSE4.1/AVX disabled in codegen.
- Allocative: 105 all-feature and 58 no-default-feature unit tests, plus 10
  doctests in each configuration (3 existing ignored). The initial patch also
  passed 54 default-feature unit tests on each of the installed nightlies.
  Coverage includes deep graphs on small thread stacks, Inferno ingest,
  poisoned/busy locks, golden accounting, and tracked storage lifecycle.
- Anstyle-query and Wincon: 8 and 11 native tests respectively with both
  windows-sys versions, including redirected pipes and a disposable console.
  The actual anstream consumer passed 41 tests.
- Locked workspace metadata selected all four patches at their existing
  versions. With normal registry sources and the same lock and Windows
  build flags, the file-search runtime test passed and the CLI returned
  only the expected file with an ignore file and a command-line exclusion.
  The execpolicy CLI parsed the shipped example, returned the expected allow
  rule for `ls -l`, and returned no rule for an unmatched command. The
  initial file-search build had failed in another local patch, and the
  initial execpolicy build had found a missing license in the local
  `arrayref` mirror. The successful runs used the ordinary registry flow
  without changing the checkout's mirror settings.

## Exact allocation tracking

[`TrackedAllocator` and `TrackedVec`](../../third_party/allocative/src/tracked_allocator.rs)
observe per-owner live allocation requests and the block sizes returned by the
allocator, without replacing the process allocator. A fresh scope attributes a
collection in isolation; cloned scopes aggregate their live blocks, while
`TrackedVec` reports only its own block to the visitor. Tests cover allocation
failure, in-place/moved resize, rollback on failed resize, alignment, zero-size
storage, retention after clear, shrink, drop, and concurrent lifetimes. On the
padded allocator fixture, the capacity-only control reports 16 bytes and fails
the test; the tracking path reports the actual allocator-returned 128 bytes.

Uninstrumented stock collections still report a model or an incomplete
estimate; the adapter cannot reconstruct allocation history or private layout.
Existing tracked weak handles preserve their modeled layout across expiry.
KD4 execpolicy does not profile its stock maps; the Starlark table adapters
already consume the exact reported requested layout. Neither consumer was
migrated solely to add bookkeeping. Runtime compatibility and the locked
dependency graph were checked without changing existing allocator selection.

## Leftmost iteration redesign: measured tradeoff

Windows x64 release build (Rust 1.99.1, contiguous NFA), against the prior
patched sources. For every run the fixture checked match count and length.
Search measurements are medians of seven iterations per process after two
warmups; the ranges are from two alternating processes per build. The input
was 16,384 `a` bytes with patterns `[a^m + b, a]` and prefilters disabled.

| m | Before (ms) | After (ms) |
| ---: | ---: | ---: |
| 64 | 1.419–1.433 | 0.282–0.288 |
| 256 | 4.826–4.834 | 0.284–0.285 |
| 1,024 | 17.852–17.997 | 0.280–0.284 |

For the same m = 1,024 dictionary with prefiltering on a 17,088-byte sparse
fixture, search took 11.2–11.9 µs before and 12.1–12.9 µs after. Reported
matcher heap increased from 12,396 to 49,713 bytes, and median construction
on that sparse-workload configuration rose from 159–161 µs to 196–198 µs.
The iterator allocates a tile only after the forward path crosses its work
threshold. Tests verify the switch, an upper bound of two reverse-byte
inspections per input byte, and output equivalence for both leftmost modes
including anchor and empty-pattern cases. These timings do not generalize to
other dictionaries or hardware. No wall-clock gains are claimed elsewhere.

Windows x64 tests do not establish native ARM64/i686 behavior; neither
target was installed.
