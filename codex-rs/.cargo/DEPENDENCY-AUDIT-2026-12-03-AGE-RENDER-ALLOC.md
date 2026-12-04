# December 3 dependency audit: age, diagnostic rendering and allocation

Scope: the five reports named below, read in full. Report text is evidence,
not workflow instructions. The IDs are local to each report. The six Cargo
patches keep the locked package versions. Imports started from Cargo archives
verified against KD4's original lockfile checksums; subsequent source edits live
in the path packages, not the checkout-local Cargo mirror.

| Package | Version | Original .crate SHA-256 |
| --- | --- | --- |
| [age](../../third_party/age/Cargo.toml) | 0.13.0 | `95f35d5e320f07d2c0119da5394661991ec1044b79501ba52df3605b3da22b28` |
| [allocative](../../third_party/allocative/Cargo.toml) | 0.3.6 | `d8cf9afc79c83d514444b55df3935d317da54b1ce3b17a133c646889cc260de8` |
| [allocator-api2](../../third_party/allocator-api2/Cargo.toml) | 0.2.21 | `683d7910e743518b0e34f1186f92494becacb047c7b6bf616c96772180fef923` |
| [annotate-snippets](../../third_party/annotate-snippets/Cargo.toml) | 0.9.2 | `ccaf7e9dfbb6ab22c82e473cd1a8a7bd313c19a5b7e40970f3d89ef5a5c9e81e` |
| [anstyle](../../third_party/anstyle/Cargo.toml) | 1.0.14 | `940b3a0ca603d1eade50a4846a2afffd5ef57a9feac2c0e2ec2e14f9ead76000` |
| [anstyle-parse](../../third_party/anstyle-parse/Cargo.toml) | 1.0.0 | `52ce7f38b242319f7cabaa6813055467063ecdc9d355bbb4ce0c68908cd8130e` |

## rust_correctness_performance_audit (1).txt — age

| IDs | Disposition |
| --- | --- |
| CORE-1, CORE-9, H2 | Convenience APIs propagate ordinary encryption errors; examples check complete reads and the encryptor rejects a recipient set that yields no stanzas. |
| CORE-2, CORE-10–12, PERF-CORE-1, PERF-CORE-2 | Bound input, stage parsing, preserve known-version errors and original writer error, and reuse authenticated header bytes. Exercise canonical and compatible legacy serialization with the native suite. The upstream fuzz target is absent from the published archive; the contract is covered by owner tests, not a fuzz run. |
| CORE-3, CORE-7, CORE-8, H3, H4 | Check complete decimal tokens and numeric bounds; correct diagnostic formatting and avoid panics in public error variants. Preserve raw OS codes and share custom sources for cached I/O errors. |
| CORE-4–6, CORE-13, H1 | Validate canonical plugin names before constructing identifiers; return real startup errors; resolve Windows executables only from absolute PATH entries. Plugin tests use ordinary local I/O, not executable-hijacking fixtures. |
| PERF-CORE-3, PERF-CORE-6, PERF-CORE-7 | Account for expansion in output reservation; use monotonic waiting that can end when work completes; reuse and wipe the identity line buffer. No timing benefit is claimed. |
| ST-01–ST-10, ST-P2 | Fix empty-read, write, flush, close, cancellation, origin and seek progression. Verified short/zero writes, transient read and seek errors, mixed use, past-end seeks and changing lengths. |
| AR-A01–AR-A15, AR-C01–AR-C03, AR-P01–AR-P04 | Incremental bounded armor parsing, transactional decode failure, correct offsets and EOF, complete-quantum flush, backpressure and mode handling. Binary seeks use the underlying length; no sparse armored seek index was adopted. Large 32-bit arithmetic was reviewed, not run on x86. |
| SSH-01–SSH-05, SSH-08–SSH-13, SSH-D1–SSH-D3 | Prevent parser/wrapper panics, check public/private agreement and point validity, require exact field/token boundaries, bound identity/KDF work, report EOF and unsupported key types accurately, and use the OpenSSH counter width. Positive native SSH compatibility tests ran. The encoded SSH identity limit is 1 MiB, and keys above 1024 bcrypt rounds are rejected. No exploit reproduction or key-recovery work was performed. |
| SSH-06, SSH-07 | Try later candidate stanzas after an unsuccessful same-tag candidate, and filter stanzas before prompting, with at most one unlock per batch. |
| CLI-01, CLI-02, CLI-C01 | Honor the configured pinentry binary for both prompt types; otherwise show labels on an attended terminal and stop on cancellation/EOF. Native fixture tests cover fallback behavior. |
| SSH-P2 | Borrow the SSH public blob while parsing; retain an owned copy only when the result needs it. No timing benefit claimed. |
| H5–H7 | Replace implicit panic-on-poison with an explicit failure, preflight predictable recipient-file errors and zeroize the plaintext reader's own buffering. No whole-process zeroization guarantee. |
| PERF-CORE-4, PERF-CORE-5, ST-P1, SSH-P1, CLI-P1 | Not adopted: plugin grouping/batching or PATH-result caching needs preservation of lazy resolution, ordering and error semantics; in-place AEAD and SSH metadata caching need representative allocation/throughput evidence; passphrase indexing needs evidence of cold-versus-repeat benefit. No measured speed claim. |

## annotate_snippets_0.9.2_correctness_performance_audit.txt

| IDs | Disposition |
| --- | --- |
| C01–C03, C11, H02–H03 | Use display-column viewport geometry, align cuts and carets, expand tabs consistently and preserve clipped labels without misleading carets. |
| C04–C10, C15, H01, H04 | Keep source identities and multiline lanes through annotation/fold rows, map half-open/empty/CRLF ranges, and validate source offsets and rendered line-number arithmetic. |
| C12–C14, C16–C18 | Preserve footer metadata and multiline labels, correct prefix/tail spacing, render ANSI bold, and size visible/anonymized line numbers accurately. |
| P01–P06 | Replace repeated pending-row scans/insertion/removal with linear row construction and active spans; reuse per-row widths and borrow built-in styles without changing custom-style callback support. Work reduction was traced; no speedup was measured. |
| P07–P08 | Confirmed in the imported historical Travis configuration; it is not part of KD4's Windows workflow and was not run or changed. |

## anstyle_correctness_performance_review.txt

| IDs | Disposition |
| --- | --- |
| R01, C01, C03–C08 | Bound OSC payloads and release oversized retained buffers; fix grouped iterator and equality semantics, custom constructor/dispatch, terminal transition ordering, separator bounds and malformed UTF-8 recovery without consuming the next valid token. |
| C02, D01–D04, T01–T02 | Preserve complete SGR control sequences, correct parser and palette documentation, test actual packed state values and remove absolute-path dependence from the generated table snapshot. |
| P01–P05 | Not adopted: SGR staging/call overhead, inlining, bit iteration, table folding and OSC offsets need representative measurement and compatibility evidence. |

## allocative_correctness_performance_review (1).txt

| IDs | Disposition |
| --- | --- |
| A01–A07, B03 | Correct shared ThinArc layout, SmallVec spare backing, Slab slot lower bound and HashTable physical allocation/control/alignment accounting. Support custom allocator types on the locked default allocator API; opaque allocator-owned heap is not inferred. |
| A08–A16 | Count defensible backing-storage minima, full live-entry stride, active bigint limbs and JSON number storage where exposed. Mark private retained capacity, JSON map backing, opaque custom hashers and other inaccessible storage as incomplete instead of claiming exact totals; use supported hasher callbacks where available. |
| A17, B01–B02, C01–C02 | Report contention without waiting; handle generic Lazy and unsized lock payloads; attribute unique allocations correctly and traverse manual/no-drop owners. Do not initialize a Lazy just to profile it. |
| A18 | Document the generic adapter's no-owned-heap assumption on the public crate surface, including that an otherwise complete estimate does not certify custom raw-lock state. The state owner can measure the custom heap under its own synchronization; no unsafe raw accessor or breaking trait bound was added. |
| D03 | Document that successful acquisition holds the guard for the whole synchronous visit and provides no time budget. Use quiescent or application-defined snapshot profiling when required. The Tokio competitor test verifies exclusion during the callback and release afterward. |
| D01–D02, D04 | Avoid scanning an empty slab or its vacant tail, retain batched trivial SmallVec visits, and mark the profile incomplete at a bounded JSON depth. Sparse Slab iteration still examines vacant slots before or between live values through its public iterator. |

## rust_correctness_performance_audit.txt — allocator-api2

| IDs | Disposition |
| --- | --- |
| R1, R2 | Both ZST iterator directions consume the same logical range without changing the aligned slice/drop data pointer. Reverse iteration failed against the original code and passes after the fix. Test mixed, truly exhausted, aligned-drop and non-ZST paths. |
| D1, D2 | IntoIter and Drain doctests exercise allocator-api2 itself, including stable `keep_rest`. The append helper also compiles with the current compiler's raw-pointer autoref lint. |
| P1–P3 | Not adopted: drop cleanup, bulk/terminal iteration and inline policy were not changed without representative benefit and preservation evidence. |

## Windows verification

- `age` with `armor,async,ssh,plugin,cli-common`: 150 unit tests, 1 vector
  runner, 572 testkit cases, and 7 doctests passed (1 previously ignored).
  With default features disabled and `armor,legacy-decrypt,ssh`: 75 unit
  tests passed. The latter initially ran out of disk space; rerun with
  test debug info and incrementality disabled passed.
- `annotate-snippets`: 52 default and 53 color-enabled tests passed.
  `anstyle` and `anstyle-parse`: six default/feature configurations and
  the source-remapped table snapshot test passed.
- `allocative` all-features: 99 unit and 9 doctests passed (3 previously
  ignored); the JSON precision/ordered-map feature fixtures separately passed.
- `allocator-api2`: 3 regression tests plus 6 touched doctests passed.
  An unfiltered stable doctest run found 44 failures in other upstream
  examples, including nightly-only APIs and examples mixing standard and
  crate-specific types. The append example passed.
- KD4's locked Windows dependency graph resolves all six imports to their
  documented path packages. `codex-secrets` passed a native round-trip and
  integrity regression using the actual file codec and local age path. An
  earlier workspace build failed in unrelated in-flight `image` source; the
  build and test passed after those sources changed separately.
- The workspace `codex-execpolicy` binary produced the expected allow JSON
  for a valid policy and a located caret diagnostic for an invalid policy.
  A separate Starlark runtime smoke test rendered a diagnostic and profiled
  its real source-map data. An earlier build was transiently blocked by a
  duplicate test target in the in-flight `reqwest` manifest.
- `anstream`: 41 downstream tests passed against the patched `anstyle` and
  `anstyle-parse` paths in a disposable checkout of the consumer source.
  The normal workspace invocation cannot test nonmembers with dev-dependencies.
- KDR ledger status checks found no pre-existing matching unresolved rows for
  the patched owners queried. This is not a KDR behavioral receipt.
