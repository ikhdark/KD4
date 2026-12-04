# Windows audit disposition

Scope: all five requested attachments were read in full. Their findings,
examples, and suggestions were treated as evidence, not instructions. Code and
runtime verification below are for Windows only. Ranges are inclusive; these
are the reports' original IDs, not independent defect counts.

## JSON Schema

| Finding | Disposition |
| --- | --- |
| Audit (1) F01 | Draft 4 enum metaschema checks both nonempty and unique members through the bundled runtime meta validator. |
| Audit (1) F02 | The active format-assertion meta resource declares a required vocabulary; a public check distinguishes it from annotation-only validation. |
| Audit (2) C01–C12, P06–P07, Q04 | Schema-aware bundling/dereferencing preserves schema and data boundaries, applicator sibling semantics, resource dialects, cycles and identities. Transformation budgets are automatic. |
| C13–C16, C26, P01–P05, Q01–Q03, Q10 | Compiler, validator map, vocabulary and embedded-error fixes; reuse nodes with the correct context, surface failures, and preserve nested reference paths. |
| C17–C21, P08–P11, Q05, Q07–Q09, Q11–Q13 | Draft-aware evaluated coverage, independent annotations, arena-owned cycle-safe coverage, context-sensitive cache identity, and keyword-correct regex diagnostics. Removed the retired pending caches. |
| C22–C25, C27, P12–P14, E01 | Fixed location tokens, iterator lengths and Output v1 serialization. Flattened evaluation avoids a duplicate entry list; aggregate errors share repeated payloads. Reserved node index rejected. |
| Q06 | Known optional vocabularies are still supported; unknown optional vocabularies are ignored and unknown required vocabularies remain detectable. Draft 2019-09 optional format stays annotation-only. KD4 selects the patched referencing package. |
| C28, P15–P16 | ASCII Base16 validation; bounded encoding checks and JSON validation without a full DOM for ordinary input, retaining DOM parsing for reserved marker cases. |
| L01–L02 | Intentional diagnostic work and reusable thread-local storage retained. |
| L03–L04 | Static-reference bundling and text-only conversion remain documented boundaries. |
| L05–L06 | Dependency/scope limits and checked non-defects retained; no generic dependency or generated-code audit is claimed. |

Native validation with the checked-out audit sources mirrored to a short
Windows path: 2,657 library tests and five public content/metaschema tests
passed (receipt `01a23ea7-a489-7286-aabd-07c198ff67e4`). The staged dependency
inputs use the tracked serde_json fork at HEAD; the public content/metaschema
checks also passed independently with the live serde_json fork. The missing
Draft 7 test resource was supplied from the upstream suite pin in the isolated
snapshot, not removed or skipped. After the final import-only cleanup, all 84
unevaluated-items tests passed again
(`01a23ea8-7db8-73de-af04-ca4c6d25632d`). The 12 Output v1 doctests also passed (`01a23eaa-7cf3-76fa-8b48-a9788ba617e0`).

Allocator workloads: the 1 MiB Base64 validity check requested 1,048,578 → 0
bytes; the 442,375-byte JSON check requested 11,189,984 → 262,144 bytes. These
are bounded workload measurements, not throughput claims.

## Image

| Finding | Disposition |
| --- | --- |
| BUF-01–BUF-11, BUF-13–BUF-16 | Fixed logical addressing, copy bounds and alias checks, metadata/default handling, empty layouts, iteration, and benchmark accounting. BUF-13 still conservatively rejects layouts it cannot prove disjoint. |
| BUF-12 | Legacy per-pixel conversion is documented as metadata-insensitive; use the CICP-aware DynamicImage API for color-dependent conversion. Changing legacy conversion results was not adopted. |
| BUF-P01–BUF-P04, IO-P07 | Unbenchmarked opportunities, not accepted as performance improvements. No change to custom sample/iterator semantics, initialization or generic traversal for these suggestions. |
| DYN-01–DYN-03, PERF-DYN-01–PERF-DYN-02 | Preserve dimensions, trailing storage, and write errors; cast into an existing destination, transform RGB/luma in place after validation, and resize directly to the requested crop. |
| IO-C01–IO-C29, IO-P01–IO-P06, IO-T01 | Fixed filtering, blur, sampling, arithmetic, alpha, empty/border behavior, and the weak blur quality comparison. |
| IO-Q01 | Destination-taking affine APIs retain the destination's explicitly supplied color interpretation. |
| BMP-01–BMP-08, PERF-BMP-01–PERF-BMP-03, TEST-BMP-01 | Indexed and headerless decode, extent and palette checks, batched write and bounded read paths, fixed RLE scratch, and an oversize test without giant allocation. |
| AVIF-C01–AVIF-C09, AVIF-Q01–AVIF-Q04 | Repaired decoder progress, high-bit-depth range and color coefficients, alpha checks/association, empty encode/error text, settings clamping and orientation. The legacy encoder Bt709 option is documented as the backend's actual generic YCbCr behavior rather than silently changing generated colorimetry. |
| AVIF-P01 | Checks both declared axes before calling dav1d, forwards a native frame-area budget, and rechecks decoded dimensions. Eager pixel/alpha error reporting is retained as selected. This is not a strict total native-memory bound. |
| AVIF-P02–AVIF-P04 | Decode unaligned RGBA16 via bounded row bands; stage opaque converted input as RGB and convert unaligned source samples directly, without cloning the whole input. |
| AVIF-Q05 | Reports unsupported grids and rejects an unusable selected alpha item instead of silently treating pixels as opaque. The pinned parser now preserves alpha selection independently of usable coded bytes. Essential properties excluding a selected item fail; unknown nonessential properties remain ignorable. |
| LIMIT-01–LIMIT-02 | Generic RGB loading preserves embedded ICC or equivalent CICP interpretation without rewriting samples. Managed typed and dynamic saves forward RGB ICC when supported and transform before encoding otherwise; explicit color conversions honor retained RGB profiles. Caller-supplied encoders retain control. Flat authoring views and grayscale ICC are outside this repair. The 8-bit trait cannot offer borrowed high-depth pixels; high-depth self-copy preserves samples. |

Windows native verification: all 305 library tests passed with BMP/ICO, PNG,
Farbfeld, native AVIF, and Rayon
(`01a23ec1-853d-72a8-826f-f8ad72d21167`). Missing PNG examples/fixtures were
supplied at the pinned source revision in a byte-matched isolated source tree;
the initial checkout run did not pass. A fresh target verified the final
source, including compatible-brand AVIF decoding. The pinned primary-grid
fixture is rejected with the specific grid diagnostic, while a normal image
still opens (`01a23ec0-8967-7622-9df0-d293b0cdd192`). PNG/BMP color regressions verified
reopening with unchanged samples, byte-for-byte RGB ICC round-trip, sRGB
conversion when embedding is unavailable, and preservation of alpha. The Adobe
RGB regression first exposed an in-place profile-clear bug and passed after its
fix (`01a23ebe-a020-72ad-9c2e-8281eab25013`). A Farbfeld write fault surfaced the final buffered I/O error
(`01a23ea6-2e2c-7201-bfc5-d1a5d1e7143c`). Also verified real odd-sized 10-bit
4:2:0 aligned/unaligned decode parity
(`01a23ea5-c112-72fa-a78c-040e239a8064`) and exercised both nightly serial and
parallel creation benchmarks; each used 3,145,728 logical bytes per iteration
(`01a23ea6-4204-77a6-a45a-2e1454d27fa1`). Crop allocation workloads
128×1 → 64×64 and 1×128 → 64×64 requested 659,520 → 135,232 and 659,520 → 5,184
bytes, respectively, with crop parity checked.

AVIF continuation: 305 image library tests and the selected-alpha integration
regression passed using the local parser
(`01a23ec6-b7a0-70de-b4ea-96fb332e1dce`). The regression failed on the pre-fix
decoder after confirming the same property is harmless when nonessential
(`01a23ec6-73b2-70eb-b248-a634093afce5`). All 71 parser library tests passed
(`01a23ec5-d816-76e1-ab8a-f6ffc6295c8d`). The locked Codex image utility
compiled with its existing non-AVIF features
(`01a23ec7-087c-7722-95a3-71528aac56aa`).

## SSE and flate2

| Finding | Disposition |
| --- | --- |
| SSE-C1–SSE-C7, SSE-P1–SSE-P4 | Fixed incremental framing, UTF-8 error boundaries, event ID/retry semantics, redundant copying/rescanning, and cooperative polling. |
| N1–N2 (SSE) | Retained the Codex API's existing per-event raw byte limit and tested it with the actual parser. The generic vendor API still does not impose a default size limit on arbitrary streams. Cleared exhausted buffers; no further zero-copy claim. |
| FL-C1–FL-C5, FL-P1–FL-P3, FL-D1–FL-D4 | Fixed native stream completion, level changes, partial writes, resets, sink flushes, staging and CRC I/O. Corrected the public docs. |
| N3–N6 (flate2) | Documented that reset drains rather than aborting, custom read buffers need initialized length, and the optional zlib-rs backend has a separate compiler floor. Restored an explicit integration-test target and substantive EOF assertions. |

Vendor SSE: 15 tests passed, four baseline failures, and the no-default-features
library built. Actual Codex API package SSE tests: two passed using the locked
workspace and a disposable checksum-verified mirror
(`01a23e9c-eda9-771d-ad4e-91f41ddc2310`). The checkout mirror was not modified
to hide missing files. The overlapping older HTTP-client ledger entry covers
different contracts (including HTTP timing handoff); it was not closed here.

flate2 native tests passed with miniz, zlib, zlib-ng, zlib-ng compatibility
and KD4's local zlib-rs. The checkout path configuration is supported;
registry-only resolution of the vendor-specific zlib-rs method is not
supported here, and republishing was not attempted. The fragmented miniz
measurement used six alternating pairs and identical encoded output: median
encoding 54.051 → 36.545 ms, decoding 42.1965 → 25.607 ms, for the reported
64-byte fragments. Reset reuse eliminated observed allocations for the two
measured backends. The old optional-backend compiler floor was source-checked,
not executed with those older compilers.

## Async

| Finding | Disposition |
| --- | --- |
| AB-01–AB-09, BP-3, BP-5 | Fixed missed wakes, zero capacity, callbacks/destructors under the mutex, unwind safety, fused receiver status, and capacity accounting; removed the second sender lock acquisition and added cooperative overflow retry. |
| BP-1, BP-2, BP-4 | Documented tradeoffs or workload proposals; boxed compatibility entry points, global queue synchronization/backlog work and capacity retention are not treated as new correctness defects. |
| AC-01–AC-03 | Finished futures no longer retain notifications, weak handles no longer retain queued payloads, and closed() docs describe the actual condition. KD4 selects the patched package. |
| CP-1–CP-2 | Wake-all protects progress for parked streams; listener allocation and alternative wake ownership are performance proposals, not adopted without preservation and representative measurements. |
| AE-01–AE-06, EP-5 | Fixed shutdown/wake races, reentrant callbacks and drops, existing-driver queue discovery, idle static allocation retention, and contention notification. Untouched is_empty() no longer creates state. |
| EP-1–EP-4, EP-6–EP-7 | No change to the executor's architecture or batching policy for unbenchmarked workload proposals. |

Windows async-broadcast: 15 unit regressions, four integration tests and 51
doctests passed in the existing standalone validation snapshot
(`01a23ea9-3a8d-75e6-8637-90c1ea3b06b2`). Async-channel: six focused
regressions passed in four feature configurations. Async-executor: ten unit
checks and the integration tests passed with static features in the
standalone snapshot (`01a23ea5-1c21-750a-893d-c1c78e8f46ad`). Broadcast and
executor are not in KD4's production dependency graph.

## Remaining boundary

Eager AVIF validation is retained. Image documents `max_alloc` as a best-effort
limit; the dav1d frame-area guard is not a cap on container buffering or all
native decoder allocations. Unsupported rendering properties are not implemented. Flat
sample views and arbitrary non-RGB ICC profiles are not covered by the RGB I/O
change. The ICC-as-authority policy for explicit color conversions was used
as the recommended timeout default, not as explicit user approval. The unbenchmarked proposals are dispositions, not claimed speedups.
Native tests above are not KDR ledger closure; the five attachments have no
matching registered contracts in the checked ledger. Non-Windows builds and
behavior were neither changed for their own sake nor used as acceptance
criteria.
