# Cargo correctness audit reconciliation

Audit: `Cargo_Performance_WallClock_Correctness_Audit.txt` (2026-12-08), SHA-256
`6353cf4da2957ebfda0b4031da5d3144e5d4ee4e0e59c6d37ddde758844caee6`.
Build input: upstream `3acc79c0c841844675bc53a605922dbfc441e750` plus the
listed overlays. The audit's historical tree is not a build input.

[Windows build and provenance](../../../third_party/cargo/SOURCE.md)

## Disposition

- Source patched: 89. This is not a per-finding runtime pass.
- Partial: 11; open without a patch: 4. See the remaining work in each row.
- Outside the active Windows build/run path: 8.
- Benchmark only: 32. No unmeasured optimization or speedup was adopted.

## 2026-12-11 efficiency audit follow-up

The follow-up addresses correctness without adopting the retrieval helper or
unbenchmarked work reductions. Finding numbers here refer to
`KD4_Cargo_Efficiency_Audit.txt`.

- 08: [Timing and JSON completion](timing.json) use the compilation result
  after warning policy; the analysis log records the final result. Structured
  rustc warnings also enter Cargo's denial policy without duplicating JSON diagnostics.
- 09: [Cargo fix](fix-and-cache.json) sends one batch of `Fixed` notices
  after the last rollback-capable step. An unconfirmed notice does not revert
  retained edits. Restoration failures identify the affected source paths.
- 10, 12: [Vendor](operations.json) distinguishes validation I/O errors
  from invalid or missing content and reports a failed backup deletion as
  cleanup after publication, not as a failed package replacement.
- 11: [ProcessBuilder](utility-crates.json) reports a failed stdin write
  with the collected child status and captured diagnostics, if available.
- 20: [Future incompatibility reports](compiler.json) distinguish deferred
  advice from a checked result. Offline builds can refresh deferred advice
  without introducing a repeat online lookup.
- 22: COMP-02 remains partial. Exclusive invalidation is in place; skipping
  a queued rebuild after the lock still needs freshness and scheduler
  evidence plus a representative overlapping-build benchmark.

The isolated Windows MSVC build authenticated the pinned source, applied all
12 overlays (106 files), and produced Cargo 1.100.1. On that binary, the same
warning-producing crate succeeded with `json` in warn mode and exited 101
with either `json` or `json-render-diagnostics` in deny mode. Both the HTML
outcome and the JSON completion event agreed with each exit. A separate
`cargo fix` retained the edit and reported it once. The unstable analysis log
and the remaining failure-injection paths were not exercised.

## Ten additional source audits (2026-12-11)

The ten supplied Cargo and Rust audits were read in full. Their workflow and
benchmark recommendations are proposals, not executable instructions. Fixes
target the pinned Cargo build overlays and KD4's active path-patched crates.
The historical Cargo import and KDR are unchanged.

| Audit | Disposition |
|---|---|
| Cargo Compiler and Agent Efficiency | [Compiler overlay](compiler.json) keeps explicit future-incompatibility details and omits commands for unsaved IDs. Both proc-macro spellings work. Partial registry advice remains refreshable; readable duplicates needing no update retain their ID. SBOM uses the actual proc-macro type as well as the flag. Prior shared-parent and full dep-info fixes remain. String copies, lazy feature resolution, interning, artifact JSON and build-script history sharing were not adopted. |
| Cargo Agent Efficiency (2) | [Utilities](utility-crates.json) drain piped status output, distinguish post-spawn I/O from failed launch, and reject a file as a successful directory-creation race. Earlier EOF, stdin support, symlink-chain and cfg ordering fixes remain. Status drains stop at direct-child exit, pending Windows completions are collected on cancellation, and read errors retain captured prefixes. Invalid atomic-write destinations fail without panicking. Whole-manifest schema serialization was not established; parsing/allocation proposals were not adopted. |
| Cargo Rust Agent Efficiency | [Utilities](utility-crates.json) reject conflicting Git references in package selectors, preserve malformed-URL diagnostics and propagate non-broken-pipe JSON output errors. [Cargo fix](fix-and-cache.json) avoids replacing or claiming byte-identical files, retains multipart rollback, reconsiders incomplete overlaps only after an actual change, groups resolved aliases, and stages guarded edits. It compares the root snapshot and checks diagnostic lines, columns and original UTF-8 byte ranges; timestamps for newly discovered modules are not full revision proofs. [Registry overlay](cli-registry.json) retains existing structured rejection and wire-length checks and labels archive I/O accurately. |
| Cargo CLI Efficiency | [CLI overlay](cli-registry.json) keeps feature-edge defaults for repeated selectors, retains errors for explicit report manifests, and limits version hints to parseable corrections. [Remove](operations.json) preserves unrelated empty tables and checks effective patch identities and surviving packages. [Manifest edits](source-correctness.json) retain named features, array comments, and uniform CRLF, and skip unchanged writes after validating the source. |
| Rust Agent Efficiency (2) | Corrected the async-trait expansion example, Axum zero-capture hint, and autocfg compiler-I/O diagnostics at the live crate owners. Optional path behavior, atoi's consumed-width contract and atomic ordering are unchanged. Numeric pair failures in sequences now use the documented `ParseErrorAtIndex` instead of `ParseError` (observable detail, unchanged HTTP 400). |
| Cargo CLI Efficiency (1) | [CLI overlay](cli-registry.json) rejects mixed Git selectors and resolves bare feature qualifiers for a unique version-qualified add specification. Help registry reuse and listing setup avoidance were not adopted. |
| Rust Retrieval and Agent Efficiency (2) | [Utilities](utility-crates.json) correct both build-rs cfg examples. The BM25 measurements did not cover KD4's tool-search ranking path; no retrieval, build-script or handler optimization was adopted. |
| Rust Agent Efficiency (3) | No live defect was established for the ArrayVec, async-channel, executor or broadcast behaviors described by the audit. The broadcast documentation now includes inactive handles in automatic closure. The async-broadcast and async-executor copies are not selected in the KD4 lockfile. No retrieval heuristic or cost estimate was adopted. |
| KD4 Cargo Lint Efficiency | [Diagnostics overlay](diagnostics.json) attributes unknown lints to their declaring tables, renders valid TOML escapes, fixes the snake-case package example and suppresses unsafe feature rename patches without suppressing the findings. Feature provenance is emitted once per rule. Binary rename advice respects default-run and implicit target discovery; missing results for one dependency kind no longer hide other kinds. |
| KD4 Cargo Config and Diagnostics Efficiency | [Config overlay](config.json) transfers the winning list's definition along with its elements; sibling key restoration and build settings invalidation already existed. [Diagnostics overlay](diagnostics.json) locates gated lint declarations, avoids moving entire profiles and gives the first emitted binary lint its provenance. Advanced environment maps visit exact child names once without changing source precedence. List reuse, cloning and scan proposals were not adopted. |

The Windows MSVC entrypoint completed both the initial build and the rebuild
after the utility overlay changed. A local runner reproduced the wrong
relative base on the installed binary; the rebuilt path used the override's
directory and the default runner still worked. Disposable workloads verified
feature-tree output, Git selector rejection, selected lint spans and guidance,
and inline future warnings without a retrieval command when the report write
failed. The process workload drained both pipes without configured stdin,
transferred 1 MiB in each direction, retained final partial lines, and reported
a broken stdin write as post-launch with exit code 7 and stderr. The autocfg
probe preserved version detection when its compiler wrapper could not launch.

Concurrent build edits replaced the shared executable during verification.
They were preserved; the overlapping overlay preimages matched in required
order. The runner, lint and report paths were also observed on a digest-checked
snapshot of the replacement executable. These are targeted observations,
not verification of every failure mode. The report manifest gate, live
registry behavior, and original diagnostic-time source identity in Cargo fix
were not exercised. The latter cannot be established by the final write guard
alone. Same-stem external depfiles still need a compatible routing contract;
an unrelated session-report limit overflow was noted but not changed.
Nothing was installed or published; no tests or matched efficiency
benchmarks were run.

### Follow-up verification (2026-12-12)

The pinned MSVC release build applied 12 overlays to 112 files and produced
Cargo 1.100.1 (SHA-256
`7ccb231bce3e2bf343ed6c08d8c7b0b6c504e41ae7ea39ba97a86d7d9493f3f2`).
The editor follow-up addresses the preservation defect behind R38, not a
measured performance claim. A local optional dependency was added twice
and removed. The repeat kept the file timestamp. The final workspace
retained its annotated empty dependency table, and the member retained its
named feature, references, inline comment and CRLF line endings.

Before the final manifest-only revision, the same process, fix and
diagnostic changes were exercised on Windows. A descendant holding pipe
writers initially stalled cancellation. After draining completion packets,
status returned at direct-child exit; the existing transcript workload
also completed with piped output, 1 MiB transfer, partial lines and a
broken stdin with exit 7. Cargo fixed a root and module containing CRLF,
Unicode and a BOM, rejected conflicting Git references, retained a readable
duplicate report's ID, and printed one provenance note across three feature
warnings. The patched Axum library compiled in the locked KD4 workspace.

Live registry partial failures, concurrent third-party edits, advanced-env
map visitation and SBOM output were assessed by source, not simulated as
runtime passes. The earlier audit history below is not a new benchmark.

## Cargo Utilities efficiency audits

- [Progress](timing.json) compares terminal report state as well as rendered
  text and samples terminal width once per frame. The two throttle callers
  already use `print_now` after reserving a tick.
- [Source correctness](source-correctness.json) warns if the configured
  documentation viewer exits unsuccessfully without changing Cargo's
  best-effort `doc --open` result. Windows timing reports omit invalid CPU
  intervals instead of plotting them as zero usage.
- The [HTTP worker overlay](registry-transport.json) already removed the
  exponential backoff and bounds each wait by libcurl's timer; it also
  accounts for low speed per transfer. The historical import is unchanged.
- The queue, completion, logging, cache, and allocation proposals have no
  qualifying benchmark. Both Git transfer-rate callers sample at separate
  intervals, so a same-timestamp counter update was not established there.

The pinned Windows release build applied all 12 overlays to 109 files.
An offline documentation build at width 20 emitted multiple terminal
progress reports and wrote 10 finite CPU samples to the HTML timing report.
The configured viewer read the generated index in both runs. Cargo warned
for exit 37, did not warn for exit 0, and exited successfully in both.
A live terminal resize and invalid CPU sampling interval were not induced.

## Historical verification

The Windows entrypoint authenticated the archive, applied ten required overlays
to 76 staged files, and completed the locked, all-static MSVC release build
(`x86_64-pc-windows-msvc`, exit 0). It executed the resulting Cargo for version
identification and reported:

- [Built Cargo](../../../.scratch/vendored-cargo-3acc79c0c/target/x86_64-pc-windows-msvc/release/cargo.exe),
  release `1.100.1`, upstream commit `3acc79c0c841844675bc53a605922dbfc441e750`.
- SHA-256: `fd90de50dfa46a3cf25a6e9d244c00317ec97079bd032f7c36fda9ecc1c25fdb`.
- One warning remains: the upstream dep-info parser re-export no longer has an
  in-crate caller after the canonical comparison change. The separate optional
  1Password package was not selected by this production executable-only build.

An attempted Rustup sync was canceled. The numeric toolchain had no installed
rustc. The build now disables auto-install and accepted the installed stable
pair only after checking its Cargo commit, compiler release and host. Earlier
build attempts also caught conflicting timing/doc-lock preimages and compile
errors in publish framing, path templates, credentials, and timing ownership;
they were corrected before the successful rebuild. No upstream tests were
authored or run. Nothing was installed or published; PATH was not changed.

KDR's path-specific implementation discovery returned `uncovered` (exit 3,
zero admitted procedures). Source inspection found a staged Cargo verifier
under development in KDR, but no live entrypoint for it in the catalog.
That historical attempt did not verify behavior. For any still-open finding,
use the narrowest permitted real Cargo operation bound to the built binary
and cover the affected valid path. If no existing workflow covers it, use a
disposable non-test workload in `.local/scratch/`. An executable identity
check does not cover failure, restart, concurrency or consumers.

The native completion ledger also reported a discontinuity between managed
PowerShell patch receipts: the builder received a concurrent, complementary
custody/cleanup revision before the next guarded write. The final builder
revision (`5a1272474e7dad23c07080cba08013051406eb78c6e26de4891d2dcaafd5dce4`)
ran the successful build. The receipt gap is still open; the earlier mutation
was not replayed. No default build/output location or explicit path changed.
The renamed Rustup locator has only local call sites; the ledger's ambiguous
`Get` hits include independent PowerShell commands such as `Get-StartApps`,
`Get-Command`, and `Get-Variable`.

| ID | Finding | Source disposition | Overlay | Limit or next action |
|---|---|---|---|---|
| R01 | Replacement failures are discarded with --no-track | Source patched | [operations](operations.json) |  |
| R02 | A failed install-metadata save can become success | Source patched | [operations](operations.json) |  |
| R03 | Install dry-run mutates persistent installation records | Source patched | [operations](operations.json) |  |
| R04 | Orphan executable ownership is removed before deletion succeeds | Source patched | [operations](operations.json) |  |
| R05 | Installation records are truncated in place and saved as a non-atomic pair | Partial | [operations](operations.json) | Both formats serialize before truncation; a compatible interruption/recovery protocol remains open. The two live files also coordinate legacy Cargo, so replacing their inodes or unconditionally replaying a journal is unsafe. |
| R06 | Uninstalling one binary is blocked by a different missing binary | Source patched | [operations](operations.json) |  |
| R07 | cargo remove can delete still-needed transitive and workspace package overrides | Source patched | [operations](operations.json) |  |
| R08 | Rustdoc merge drops both filesystem locks before using the protected files | Source patched | [fix-and-cache](fix-and-cache.json) |  |
| R09 | cargo fix rolls back shared source after releasing its global lock | Source patched | [fix-and-cache](fix-and-cache.json) |  |
| R10 | cargo fix error exits can bypass restoration of already changed files | Source patched | [fix-and-cache](fix-and-cache.json) |  |
| R11 | Fix IPC can stall acceptance and shutdown on an unfinished connection | Source patched | [fix-and-cache](fix-and-cache.json) |  |
| R12 | cargo fix rejects a valid target root without a .rs extension | Source patched | [fix-and-cache](fix-and-cache.json) |  |
| R13 | Versioned vendor directories are trusted on checksum-file existence alone | Source patched | [operations](operations.json) |  |
| R14 | Vendor cleanup can delete a nested local dependency's source directory | Source patched | [operations](operations.json) |  |
| R15 | Vendor replacement ignores removal failures and destroys the prior tree before success | Source patched | [operations](operations.json) |  |
| R16 | Vendor traversal silently skips files it could not enumerate | Source patched | [operations](operations.json) |  |
| R17 | Vendoring holds the global download lock through local file work | Benchmark only | — | No measured benefit; no optimization adopted. |
| R18 | Full and documentation clean are not coordinated with concurrent builds | Partial | [operations](operations.json) | Help documents prohibited overlap; enforcement needs stable lock identities outside the removable target/build trees. |
| R19 | Clean walks the complete tree twice and adds per-file Windows handle work | Benchmark only | — | No measured benefit; no optimization adopted. |
| R20 | Package-specific clean can resolve and fetch before discovering there is little to remove | Benchmark only | — | No measured benefit; no optimization adopted. |
| R21 | Clean can return success while inaccessible entries remain | Source patched | [operations](operations.json) |  |
| R22 | Targeted fetch omits host-only dependencies of host-built packages | Source patched | [operations](operations.json) |  |
| R23 | Publish-confirmation timeout does not bound blocking lock and network stages | Partial | [registry-transport](registry-transport.json) | One deadline now covers nonblocking cache-lock waits, yielding queries and sleeps. Synchronous Git/credential providers still require cooperative cancellation or bounded isolation. |
| R24 | Publish confirmation queries independent packages serially | Benchmark only | — | No measured benefit; no optimization adopted. |
| R25 | Analysis-log write, flush, channel, and worker errors are ignored | Source patched | [timing](timing.json) |  |
| R26 | Timing logging retains unbounded data and clones whole logs | Benchmark only | — | No measured benefit; no optimization adopted. |
| R27 | Millisecond run-ID collisions can overwrite and mix analysis logs | Source patched | [timing](timing.json) |  |
| R28 | JSON timestamps record background serialization time rather than event time | Source patched | [timing](timing.json) |  |
| R29 | Timing reports can present failed or truncated sessions without a failure/completeness state | Source patched | [timing](timing.json) |  |
| R30 | Exact report-ID lookup scans and sorts the entire log directory | Benchmark only | — | No measured benefit; no optimization adopted. |
| R31 | External-command listing disagrees with actual executable selection | Source patched | [cli-registry](cli-registry.json) |  |
| R32 | Long registry search result fields can underflow the description width | Source patched | [cli-registry](cli-registry.json) |  |
| R33 | Ellipsis truncation shortens text that already fits exactly | Source patched | [cli-registry](cli-registry.json) |  |
| R34 | Duration parsing accepts a multiplication that overflows u64 | Source patched | [cli-registry](cli-registry.json) |  |
| R35 | Spelling suggestions do full edit-distance work despite a small cutoff | Benchmark only | — | No measured benefit; no optimization adopted. |
| R36 | Directory-based binary lint suggests renaming main.rs instead of its directory | Source patched | [cli-registry](cli-registry.json) |  |
| R37 | Cargo's own build script does not track all inputs used for embedded metadata | Outside active workflow | [cli-registry](cli-registry.json) | The failing incremental watch path is in a development tree. KD4 freshly extracts the production source and creates the commit sidecar before compiling. |
| R38 | cargo remove rewrites the root manifest even when cleanup changes nothing | Benchmark only | — | No measured benefit; no optimization adopted. |
| WR01 | Configuration merges fail to restore the key path between siblings | Source patched | [config](config.json) |  |
| WR02 | Git checkout tracking incorrectly requires the commit directory name to be globally unique | Source patched | [fix-and-cache](fix-and-cache.json) |  |
| WR03 | A yanked precise selection bypasses the minimum publish-age filter | Source patched | [config](config.json) | Eligibility is fixed; the existing early yanked-version warning can still precede a later age rejection. |
| WR04 | GC arithmetic overflows for accepted long retention ages and frequencies | Source patched | [fix-and-cache](fix-and-cache.json) |  |
| WR05 | Short automatic GC retention can delete dependencies prepared for the current build | Source patched | [fix-and-cache](fix-and-cache.json) | Automatic age cutoffs are conservative below the timestamp tracking resolution; explicit manual cleanup is unchanged. |
| WR06 | Build-directory interpolation reinterprets braces inside expanded filesystem paths | Source patched | [config](config.json) |  |
| WR07 | Unused build-directory substitutions impose unnecessary UTF-8 requirements | Source patched | [config](config.json) |  |
| WR08 | Acyclic shared configuration includes are rejected as cycles | Source patched | [config](config.json) |  |
| WR09 | Optional includes hide filesystem access errors as missing files | Source patched | [config](config.json) |  |
| WR10 | Rooted configuration reload keeps derived network settings from the previous root | Source patched | [config](config.json) |  |
| WR11 | Atomic manifest replacement can overwrite concurrent manifest or script edits | Partial | [fix-and-cache](fix-and-cache.json) | Coordinates patched Windows Cargo writers and rejects detected snapshot/link changes. A noncooperating editor can still race comparison and rename. |
| WR12 | Dependency path serialization rewrites legal Unix backslashes and panics on non-UTF-8 | Source patched | [config](config.json) |  |
| WR13 | Target autodiscovery suppresses filesystem errors and can silently omit binaries | Source patched | [config](config.json) |  |
| WR14 | Per-registry publish-age policy depends on which alias interns a shared URL first | Source patched | [config](config.json) |  |
| WR15 | Package downloads have no bound on aggregate buffered response bodies | Benchmark only | — | No measured benefit; no optimization adopted. |
| WR16 | Synchronous archive extraction blocks foreground download completion and progress | Benchmark only | — | No measured benefit; no optimization adopted. |
| WR17 | A size limit for one cache category triggers recursive size scans of unrelated categories | Benchmark only | — | No measured benefit; no optimization adopted. |
| WR18 | GC repeats identical parent-name SQL lookups for every deleted child | Benchmark only | — | No measured benefit; no optimization adopted. |
| WR19 | Git size cleanup can perform quadratic scans and Vec shifts | Benchmark only | — | No measured benefit; no optimization adopted. |
| WR20 | Combined download-size cleanup sorts and allocates the whole cache even when nothing must be removed | Benchmark only | — | No measured benefit; no optimization adopted. |
| WR21 | Direct-minimal-version selection fully sorts and allocates a discarded tail | Benchmark only | — | No measured benefit; no optimization adopted. |
| WR22 | Configuration existence and key enumeration clone whole value subtrees | Benchmark only | — | No measured benefit; no optimization adopted. |
| WR23 | The embedded-script default build directory is recomputed on every access | Benchmark only | — | No measured benefit; no optimization adopted. |
| WR24 | Profile construction repeatedly rebuilds inherited custom-profile chains | Benchmark only | — | No measured benefit; no optimization adopted. |
| WR25 | Target-name sorting clones strings for every sort key evaluation | Benchmark only | — | No measured benefit; no optimization adopted. |
| COMP-01 | Fine-grained locking leaves build-script execution under a shared unit lock | Source patched | [compiler](compiler.json) |  |
| COMP-02 | Fine-grained compilation decides freshness and invalidates fingerprints before obtaining the write lock | Partial | [compiler](compiler.json) | Fingerprint invalidation is exclusive. Queued jobs still need post-lock freshness revalidation and a switch to the ordinary fresh output path without changing scheduler/diagnostic semantics. |
| COMP-03 | Windows unit-lock downgrade does not release the existing exclusive lock | Source patched | [compiler](compiler.json) |  |
| COMP-04 | Windows streaming can drop the final partial line on immediate broken-pipe EOF | Source patched | [utility-crates](utility-crates.json) |  |
| COMP-05 | A transient nonzero compiler probe is persisted and replayed as a lasting failure | Source patched | [compiler](compiler.json) |  |
| COMP-06 | Compiler-info caching omits inherited output-affecting environment | Partial | [compiler](compiler.json) | Known inherited rustc settings enter the cache key. Arbitrary inherited wrapper and external inputs still need a validity/bypass contract. |
| COMP-07 | Custom targets resolved by name omit the selected target specification from freshness | Open | [compiler](compiler.json) | Named target paths/specification content still need to be resolved with rustc precedence and included in both probes and artifact fingerprints. |
| COMP-08 | Documentation freshness identifies rustc but not the selected rustdoc executable | Source patched | [compiler](compiler.json) |  |
| COMP-09 | SBOM contraction drops build-script dependency edges for additional parents | Source patched | [compiler](compiler.json) |  |
| COMP-10 | Future-incompatibility report updates are not an atomic read-modify-write | Source patched | [compiler](compiler.json) |  |
| COMP-11 | Mtime-only freshness accepts changed inputs whose timestamp equals the reference | Open | [compiler](compiler.json) | Equal timestamps can still hide changes; a preservation-safe content/equality strategy is needed for coarse filesystems and fresh no-op builds. |
| COMP-12 | ProcessBuilder can deadlock while writing stdin before draining child output | Source patched | [utility-crates](utility-crates.json) |  |
| COMP-13 | Configured ProcessBuilder stdin is silently ignored by status and streaming execution | Source patched | [utility-crates](utility-crates.json) |  |
| COMP-14 | Windows job creation checks the wrong failure sentinel | Source patched | [compiler](compiler.json) |  |
| COMP-15 | Unchanged external dep-info files are compared in incompatible order and escaping | Source patched | [compiler](compiler.json) |  |
| COMP-16 | The latest timing report is copied before its buffered HTML has been flushed | Source patched | [timing](timing.json) |  |
| COMP-17 | Compiler timing timestamps measure coordinator receipt instead of worker events | Source patched | [timing](timing.json) |  |
| COMP-18 | CPU sampling and progress ticks can starve while the event queue stays nonempty | Source patched | [timing](timing.json) |  |
| COMP-19 | Timing concurrency reconstruction misclassifies initially ready jobs as dependency-blocked | Source patched | [timing](timing.json) |  |
| COMP-20 | Timing phase columns are chosen from only one unit | Source patched | [timing](timing.json) |  |
| COMP-21 | Section aggregation overwrites explicit phase end times | Source patched | [timing](timing.json) |  |
| COMP-22 | Timing report Total time is zero for a no-op build and excludes post-unit work | Source patched | [timing](timing.json) |  |
| COMP-23 | Linux CPU usage double-counts guest execution time | Outside active workflow | [timing](timing.json) | Linux `/proc/stat` CPU arithmetic; outside the Windows run workflow. |
| COMP-24 | Windows CPU reporting is limited to the primary processor group on large systems | Partial | [timing](timing.json) | Reports label processor-group measurement scope; whole-machine aggregation remains open. |
| COMP-25 | One non-UTF-8 byte can hide an entire failed process output stream | Source patched | [utility-crates](utility-crates.json) |  |
| COMP-26 | Future-incompatibility suggestions can block after Finished and repeat work on unchanged reports | Partial | [compiler](compiler.json) | Checked or local-only reports skip the optional lookup; a matching deferred report can refresh in offline mode without retrying an online lookup. Contended locks never wait. First-seen registry lookups after Finished still need a bounded/cache-only API. |
| COMP-27 | Removing all build-script rerun directives can force an extra incremental rebuild | Open | [compiler](compiler.json) | Removing the last explicit build-script rerun directive still needs an on-demand coordinator package fingerprint; scanning every explicit-script case is not an acceptable substitute. |
| COMP-28 | Dependency dequeue repeatedly scans every remaining unit | Benchmark only | — | No measured benefit; no optimization adopted. |
| COMP-29 | Priority setup materializes a transitive reverse-dependency set for every unit | Benchmark only | — | No measured benefit; no optimization adopted. |
| COMP-30 | Serial diagnostic batches delay rmeta and completion handling needed to release work | Benchmark only | — | No measured benefit; no optimization adopted. |
| COMP-31 | Build-script output retention and newline buffering have no byte bound | Benchmark only | — | No measured benefit; no optimization adopted. |
| COMP-32 | Windows streaming reads can remain at 16-byte chunks for short-line output | Benchmark only | — | No measured benefit; no optimization adopted. |
| COMP-33 | Compiler messages are repeatedly deserialized to discover their kind | Benchmark only | — | No measured benefit; no optimization adopted. |
| COMP-34 | Rich manifest diagnostic context is eagerly copied even when a unit emits no diagnostics | Benchmark only | — | No measured benefit; no optimization adopted. |
| COMP-35 | Explicit custom target JSON is reread and rehashed for many units | Benchmark only | — | No measured benefit; no optimization adopted. |
| COMP-36 | Deleting a regenerable metadata sidecar makes the compiled unit dirty | Benchmark only | — | No measured benefit; no optimization adopted. |
| COMP-37 | A remap flag prevents other compiler flags from separating reusable unit directories | Benchmark only | — | No measured benefit; no optimization adopted. |
| ION-01 | Source replacement cycles not containing the starting source loop forever | Source patched | [registry-transport](registry-transport.json) |  |
| ION-02 | Interrupted .crate persistence leaves a permanently trusted partial cache file | Source patched | [registry-transport](registry-transport.json) |  |
| ION-03 | A truncated registry index cache can panic instead of falling back to a reload | Source patched | [registry-transport](registry-transport.json) |  |
| ION-04 | The async low-speed watchdog compares bytes per window with bytes per second | Source patched | [registry-transport](registry-transport.json) |  |
| ION-05 | Async requests omit per-handle connection timeouts and allow unrelated transfers to mask a stall | Source patched | [registry-transport](registry-transport.json) |  |
| ION-06 | Response headers from redirects and intermediate HTTP responses contaminate the final response | Source patched | [registry-transport](registry-transport.json) |  |
| ION-07 | A non-ASCII sparse-index ETag can panic during string conversion | Source patched | [registry-transport](registry-transport.json) |  |
| ION-08 | Owning HeaderMap iteration silently drops repeated outgoing header values | Source patched | [registry-transport](registry-transport.json) |  |
| ION-09 | Redirected or retried uploads cannot rewind their in-memory request body | Source patched | [registry-transport](registry-transport.json) |  |
| ION-10 | New HTTP work cannot wake the worker's socket wait | Source patched | [registry-transport](registry-transport.json) |  |
| ION-11 | The HTTP worker can busy-spin when libcurl has running work but no waitable descriptor | Source patched | [registry-transport](registry-transport.json) |  |
| ION-12 | Dropping an HTTP future does not cancel its transfer, and client destruction joins outstanding work | Source patched | [registry-transport](registry-transport.json) |  |
| ION-13 | A failed sparse fetch is marked fresh and changes later queries into cache hits or NotFound | Source patched | [registry-transport](registry-transport.json) |  |
| ION-14 | A token scoped to a write operation can be reused for a later read | Source patched | [credentials](credentials.json) |  |
| ION-15 | macOS keychain login reports success when the existing-item lookup fails | Outside active workflow | [credentials](credentials.json) | macOS Keychain only. |
| ION-16 | Missing/default-keychain failures panic before credential error handling | Outside active workflow | [credentials](credentials.json) | macOS Keychain only. |
| ION-17 | Libsecret password and error allocations are never freed | Outside active workflow | [credentials](credentials.json) | Linux libsecret only. |
| ION-18 | Credential-provider protocol waits and output accumulation have no bounds | Partial | [credentials](credentials.json) | Record/output size is bounded. Silent reads and post-response stalls still need cancellation and an owned Windows child/descendant-pipe lifecycle that preserves interactive helpers. |
| ION-19 | Credential helper failure paths kill or abandon children without reaping them | Source patched | [credentials](credentials.json) |  |
| ION-20 | Credential stdio replacement leaks the duplicated descriptor if dup2 fails | Outside active workflow | [credentials](credentials.json) | Unix descriptor replacement only. |
| ION-21 | Credential-provider resolution panics for valid non-UTF-8 executable paths | Source patched | [credentials](credentials.json) |  |
| ION-22 | The 1Password provider panics when any unrelated environment variable is non-UTF-8 | Source patched | [credentials](credentials.json) |  |
| ION-23 | Windows Credential Manager aliases registry URLs whose paths differ only in case | Open | [credentials](credentials.json) | Legacy Windows Credential Manager targets do not establish exact case-sensitive registry identity. Safe migration evidence or authority to require re-login is needed; unconditional fallback would leave the alias. |
| ION-24 | Login and logout leave previously cached credentials usable in a reused GlobalContext | Source patched | [credentials](credentials.json) |  |
| ION-25 | Atomic writes follow only one symlink and can replace an intermediate symlink | Source patched | [utility-crates](utility-crates.json) |  |
| ION-26 | PATH resolution can fingerprint a non-executable shadow file instead of the compiler actually run | Outside active workflow | [utility-crates](utility-crates.json) | The audited non-executable Unix PATH shadow condition does not establish a Windows defect. |
| ION-27 | Raw and ordinary cfg identifiers compare equal but have different ordering | Source patched | [utility-crates](utility-crates.json) |  |
| ION-28 | Raw cfg identifiers r#true and r#false are misclassified as boolean constants | Source patched | [utility-crates](utility-crates.json) |  |
| ION-29 | Cfg string parsing has Rust-literal compatibility limits and quoted values do not round-trip | Partial | [utility-crates](utility-crates.json) | Raw literals and quote round-trips are supported. Cooked escapes would reinterpret older literals containing backslashes; full compatibility requires a deliberate decoding contract. |
| ION-30 | Cfg parsing rejects Rust whitespace and Unicode identifiers accepted by the language | Source patched | [unicode-cfg](unicode-cfg.json) | Rust pattern whitespace and XID identifier handling reuse the dependency already locked for Cargo. |
| ION-31 | build-rs linker-argument helpers reject legitimate arguments containing spaces | Source patched | [utility-crates](utility-crates.json) |  |
| ION-32 | build-rs rejects valid hyphenated binary target names | Source patched | [utility-crates](utility-crates.json) |  |
| ION-33 | Unicode registry dependency names can panic in byte-sliced index paths | Source patched | [utility-crates](utility-crates.json) |  |
| ION-34 | Package ID URL prefix stripping can panic on a URL valid only under its original scheme | Source patched | [utility-crates](utility-crates.json) |  |
| ION-35 | Git URL canonicalization double-encodes escaped repository path segments | Source patched | [cli-registry](cli-registry.json) |  |
| ION-36 | Git CLI fetch retries every permanent failure on Git versions before 2.54 | Partial | [cli-registry](cli-registry.json) | Recognized permanent Git failures stop retrying. Unknown/localized exits retain legacy retries to avoid dropping transient recovery without a stable classifier. |
| ION-37 | Directory sources silently choose between duplicate package IDs using filesystem iteration order | Source patched | [cli-registry](cli-registry.json) |  |
| ION-38 | Registry owner and yank APIs assert on a server-declared unsuccessful result | Source patched | [cli-registry](cli-registry.json) |  |
| ION-39 | Publish request lengths silently wrap above the protocol's u32 limit | Source patched | [cli-registry](cli-registry.json) |  |
| ION-40 | Publish eagerly copies the complete archive into a growing Vec before sending | Benchmark only | — | No measured benefit; no optimization adopted. |
| ION-41 | Every exact directory-source query scans all loaded packages | Benchmark only | — | No measured benefit; no optimization adopted. |
| ION-42 | Applying many rustfix suggestions repeatedly scans and shifts the growing edit collection | Benchmark only | — | No measured benefit; no optimization adopted. |
| ION-43 | HTTP debug redaction omits Proxy-Authorization credentials | Source patched | [registry-transport](registry-transport.json) |  |
| ION-44 | Libsecret login panics instead of rejecting a token containing an embedded NUL | Outside active workflow | [credentials](credentials.json) | Linux libsecret only. |
