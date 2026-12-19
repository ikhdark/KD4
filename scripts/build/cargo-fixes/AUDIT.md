# Cargo correctness audit reconciliation

Audit: `Cargo_Performance_WallClock_Correctness_Audit.txt` (2026-12-08), SHA-256
`6353cf4da2957ebfda0b4031da5d3144e5d4ee4e0e59c6d37ddde758844caee6`.
Build input: upstream `3acc79c0c841844675bc53a605922dbfc441e750` plus the
listed overlays. The audit's historical tree is not a build input.

[Windows build and provenance](SOURCE.md)

## Second Windows integration, 2026-12-18 (local time)

This pass uses the pin in [SOURCE.md](SOURCE.md). The following inventory
supersedes next actions only where it gives new evidence. A = correctness,
B = unnecessary work, C = measured bottleneck, D = needs measurement,
E = unsupported and F = preserved behavior. Source checks include exact
composition plus inspection of owner and consumer paths. They are not
runtime passes. The isolated release exercised 32 overlays, 1,936 exact
edits to 175 upstream files, and the create-only observation module. No
tests ran. The earlier release is the comparison arm, not the installation.

### Integration inventory

| # | Production path and disposition | Verification boundary |
|---|---|---|
| 1 | A [Freshness](invalidation.json): track package membership and newest ties, lexical dep-info and unit environment, compiler/wrapper identity, forced roots reached through dependencies, merge flags and pending work. | Integrated with 4/5/9. Older fingerprints require a rebuild. No universal protection against deliberately restored timestamps or opaque wrapper inputs. |
| 2 | A [Graph](graph.json): scope effective targets to feature partitions, propagate artifact root through host units, hash normalized children, track dev-only edges and keep documentation per output layout. | Merged target filtering with 6. Host proc macros and Windows targets compiled; nightly cross-target permutations not exercised. |
| 3 | A [Queue](queue.json): disconnect bounded sends and pending replies before scoped joins on coordinator unwind; propagate diagnostic-server launch failures. | F jobserver, pipelining and queue priority preserved. No forced panic. D COMP-28–30. |
| 4 | A [Probes](probes.json): distinguish compiler, wrappers, unstable controls, shell argument files and cache eligibility. | Warm feature-tree trace: three compiler info cache hits. No arbitrary wrapper validity claim. |
| 5 | A [Scripts](build-script.json): bind parsed output and generated-tree signature to the same generation, propagate script metadata and host paths, avoid committing a failed rewind. | Missing staged file recovered by script plus consumer, below. Signature uses names, types, sizes and mtimes, not full content. D traversal cost for large generated trees. |
| 6 | A [Resolver](resolver.json): preserve candidate-specific conflict proofs, native links after replacement, modern checksums, dev/default/weak feature activation and package identity. | Feature trees matched for both sandbox states. F retained WR03/14. No registry refresh. |
| 7 | A [Manifests](manifest.json): lexical workspace and exclusion handling, discovery errors, inherited and target-specific fields, editor preservation. | 102-package metadata identical; WR11 still partial. |
| 8 | A [Windows paths](paths.json): include link timestamps, resolve relative writes through junction parents, use native long-path handles and deduplicate cleanup entries. | Combined last-hardlink counting with 13. No destructive clean, exotic reparse chain or kernel operation count. |
| 9 | A [Artifacts](artifacts.json): profile aliases, shared output and rustdoc ownership, retained merge parts, collect same-path depfile rules before publication. | Retained 1's merge-input identity. Cross-invocation same-stem routing and concurrent full clean remain unresolved. |
| 10 | A [Sources](sources.json): separate local extractions by checksum, verify incomplete cache recovery, preserve usable offline records, cancellation and Git/registry failure distinctions. | Local registry entries need a first extraction in the new layout. Frozen checks used private caches. No online/provider operation. |
| 11 | A [Settings](settings.json): layered config precedence, includes, install reload, environment casing and explicit empty target flags. | Windows workspace config loaded; not every override combination exercised. |
| 12 | A [Output](output.json): preserve worker error on auxiliary failure, prevent incomplete diagnostic caches from validating a unit, retain report history and correct rename advice. | JSON and HTML consumers exercised. COMP-26 and short/full cache presentation remain partial. |
| 13 | A [Commands](commands.json): install inventory and mixed options, cleanup accounting, new workspace membership, vendor, fix and GC size arithmetic. | R05/18/23 still partial. No destructive operations against user data. |
| 14 | A [Utilities](shared.json): metadata names, child control handling, schema validation, package identity and archive framing. | Checked build-rs with unstable feature and optional 1Password executable separately, without running either. ION-29 unchanged. |
| 15 | A [Dispatcher](../cargo_dispatch.rs): guard recursive probe and keep job armed on abnormal wait/I/O failure. | Local dispatcher implicit and explicit 1.99.1; no forced process termination or machine installation. |
| 16 | A [Leases](../cargo-lane-launch-lease.ps1) and [cleanup](../cargo-lane-trash-cleanup.ps1): validate generation fields and indirect paths; record retry backoff only after acceptance. | PowerShell parsing and source inspection. F reserves unchanged. Python admission gaps below. |
| 17 | A [Direct compiler](../common-rust-env.ps1) and [publisher](../../install/publish-local-codex.ps1): distinguish real cache wrappers, bind selected wrapper/linker and Cargo dispatcher, payload and locator bytes. | Import-only input snapshot succeeded. F release, PGO, stack, CRT, CPU constraints and user overrides retained. No deployment. |
| 18 | A Publisher skip key v7 includes ignored bundled skill inputs and empty directories without changing the file-only receipt. F workspace settings; corrected obsolete dependency comments. | Snapshot counted 55 sample files. Independent Python mirror still incomplete. No crate split or dependency upgrade. |
| 19 | A/B KD4 command-analysis and shell-command: classify resolved alias restrictions, config and Cargo home, literal workspace prefixes, target specs, clustered flags, cargo-real completion and short errors. | Libraries compiled. No live harness replacement, broad proof reuse or inference savings inferred. |
| 20 | A [Measurement](measurement.json): separate fingerprint decisions from observed work, graph impact from causation, include phase coverage and terminal failures. | HTML and JSON read back. Overlapping waits are sums, not elapsed or spare capacity. COMP-24 remains group scoped. |

### Historical disposition and limits

All 144 original rows below retain their history. The 89 source-patched rows
retain their guards and the eight exclusions are not new passes. R38's editor
repair stands. The other 31 benchmark-only rows remain D, not proven savings:
R17/19/20/24/26/30/35, WR15–25, COMP-28–37 and ION-40–42. B: dequeue
still scans the remaining map; neither a heap nor new priority policy has
a measured end-to-end advantage. E: don't infer a win from extra jobs,
skipping freshness, dropping features or reducing release quality.

COMP-02/06/07/11/27 have source repairs across both passes, not exhaustive
runtime coverage. Remaining limits include crash-safe paired legacy install
records (R05), locks outside deleted trees (R18), synchronous providers
(R23, ION-18), noncooperating writers (WR11), CPU groups (COMP-24),
first automatic online advice without a bounded cache-only API (COMP-26),
legacy credential target case migration (ION-23), cooked cfg escape
compatibility (ION-29) and localized Git retries (ION-36). No silent
credential migration, protocol change or forced helper timeout.

No Python added or changed. The previous admission findings (config names
containing equals, inline includes, directory scan errors, CPU floor and
mixed cold limits) are not closed. The lane recognizer still distinguishes
only cargo, not direct cargo-real. The managed source mirror has different
exclusions from bundled skills. The optional spool qualifier does not
recognize build-started; absence of qualified retention is not zero work.

### Measurements and provenance

- Verified SHA-256 of the pinned archive and compared the actual second
  build stage with an independent composition: 3,051 matching files/link
  targets including the new module, plus the expected git-commit-info.
  88 production files differed from the initial composition. The initial
  scratch payload matched ff531206… below; installed cargo-real.exe was
  9f765e38… despite the same upstream version. The new locked all-static
  x86_64 MSVC release was
  `f17b6c1591f99cb9595b0e03d2cfaf14db512e562722e9fa528ab4b9f880b547`.
  The isolated dispatcher was
  `43959405a169342f4ba9f27417a020dda2ff2a814070def0c2a4b9efb817726a`.
  Bootstrap: 43.79 s Cargo time, 32 jobs, 7.3 ms resource wait,
  3,001 MiB peak job commit, 20.0% average host CPU. The cold admission
  label does not imply an empty bootstrap target.
- Initial composition exposed overlapping hardlink, target and rustdoc
  edits. The first release compile found a tracing binding collision,
  an ambiguous stable hasher finish and dependency lifetimes. Corrected
  those inputs before rebuilding. The KD4-only offline cache lacked an
  upstream locked dependency; the private bootstrap cache resolved it.
- Frozen KD4 checks used the dispatcher, rustc 1.99.1, lld-link and
  16 jobs. Of 819 workspace lock entries, 48 names had multiple versions.
  Potential local non-dev reverse reach: 81 packages for absolute-path,
  60 direct dependents for protocol. One initial cold command-analysis
  check took 31.48 s, 527 dirty units. Its observed last-release chain
  included syn, serde_derive, jsonschema, protocol (10.89 s), file-system,
  file-watcher, git-utils, prompts, tools and command-analysis. Not a
  critical-path estimate. A real protocol edit preceded 13 dirty units;
  a later no-op reused all 527. Concurrent edits included tree-sitter
  inputs. Do not compare those times to the new three-library selection.
- The integrated command-analysis, shell-command and skills check ran
  532 units including 57 scripts, 20.38 s; resolution 0.4 s and graph
  construction under 0.05 s. After the admission-path repair the check
  reused 525 of 532, 2.65 s. It emitted 475 artifact messages for 395
  distinct package IDs plus 57 script messages. Unchanged check repeats
  were refused, not counted. Release skills library: 64 dirty units,
  4.90 s. A single warm tree trace showed 204 root-manifest candidate
  visits for codex-rs, not 204 parses. Workspace discovery, resolution,
  fingerprint reads, generated-tree checks, diagnostics and publication
  still apply to fresh invocations.
- Matched frozen skills library builds: ABBA twice then BAAB twice with
  crossed binary directories, eight per arm. New targets, populated
  offline home, then warm no-ops. Every cold run had 64 dirty units;
  every warm run had 64 fresh, zero executed scripts despite ten script
  messages. Median Cargo seconds, initial → integrated: cold 4.965 →
  4.800, warm 0.305 → 0.300. The first cold block regressed (5.34 →
  5.865); the second did not (4.49 → 4.425). Background contention,
  varying compiler durations and overlapping ranges preclude a speed claim.
  With one generated license moved out of each disposable target, the
  baseline rebuilt the library alone and left 54 of 55 files. The new
  build reran the script and library; all 55 files matched source hashes
  and all 24 subdirectories were present.
- Tool-inclusive elapsed ms for frozen no-deps metadata and normal/build
  command-analysis tree, same dispatcher: initial ABBA ×3 medians 203 →
  468.5 and 597.5 → 1,034. Version-only probes also showed startup delay.
  Repeating with both directory placements (eight per arm) gave 203.5 →
  203 and 524 → 550, overlapping ranges. Outputs matched within each
  series. Cause of the transient latency not established. Runtime feature
  trees matched between builds both with and without sandbox; enabling it
  selected v8_enable_sandbox. No calibrated subscription or model time
  comparison.
- In the 2026-12-18 LOCAL-KD session directory, inline completed direct
  cargo check items from codex-rs had 112 distinct thread/execution IDs,
  49 exits 0 and 63 exits 101. 76 records belonged to 26 repeated
  thread/turn/argv groups. Not proof of unchanged source or waste.
  Separately, of 207 local check resource receipts, 154 warm-class and
  53 cold-class, median admission waits were 112 and 107 ms and median
  peak job commits 2,531 and 3,555 MiB. One warm reservation was exceeded.
  Includes failures; active reservations are not throughput. No isolated
  linker duration, filesystem syscall census or causal model-time estimate.

## Windows integration, 2026-12-18

The 144 numbered rows below are the historical dispositions, not a current
pass count. This follow-up supersedes their next actions where noted. A =
correctness, B = unnecessary work, C = measured bottleneck, D = needs
measurement, E = unsupported, F = retained behavior. Coverage is by owner;
a guarded source change and a successful release build are not runtime proof
of every branch. All 20 assignments used the same authenticated base.

| # | Owner / source evidence | Result and limits |
|---|---|---|
| 1 | [Fingerprinting](invalidation.json) | A: COMP-02 orders fine-grained reservations, retries with cleared observations and selects freshness under retained guards. COMP-11 ties require witnesses or a conservative rebuild. Strict dep-info decoding, tracked environment, short hash committed last and pending rustdoc merges. Depends on shared Windows environment semantics and build scripts. Same-tick mutation, contention and crash recovery not exercised. |
| 2 | [Unit graph](graph.json) | A: partition feature resolution until dependency identity is known; select packages by full ID, match target filters across partitions and use host predicates for build dependencies. F: preserve final sharing, profile separation and SBOM edges. |
| 3 | [Job queue](queue.json) | A: single metadata notification, fallible worker spawn, keep-going recovery, preserve actual errors over warning denial and distinguish optional scrapes from required work. F: jobserver and pipelining retained. D: COMP-28–30. |
| 4 | [Compiler](probes.json) | A/B: COMP-06 bypasses persistent wrapper probes without a validity contract; empty wrapper overrides are not files. COMP-07 checks builtin precedence and named target content; response file inputs and malformed probe results tracked. Custom target and arbitrary wrapper behavior not exhaustively verified. |
| 5 | [Build scripts](build-script.json) | A: COMP-27 requests a package fingerprint from the coordinator only on transition to implicit tracking. Track lost output, metadata, generated inputs, host tools and proc-macro search paths. No deliberate interruption or rerun-directive transition measured. |
| 6 | [Resolution](resolver.json) and [caller](commands.json) | A: activation ages, patch aliases, replacement edges, lock decoding and optional path dependencies. F: WR03/14 eligibility guards remain; no live registry operation. |
| 7 | [Manifests](manifest.json) | A: nested/excluded roots, inheritance cycles, literal glob roots, discovery errors, target-specific declarations and editor preservation. B: only check explicit membership when an exclusion matched. WR11 remains partial for noncooperating writers. |
| 8 | [Windows paths](paths.json) | A: lookup extensions, link timestamps, long temp names, root link traversal and overlapping dry-run accounting. No claim for arbitrary reparse chains or measured system-wide stat counts. |
| 9 | [Artifacts](artifacts.json) | A: distinguish shared outputs, sidecars and locks; stage Windows replacements. F: explicit roots retained. External same-stem depfiles and full-clean coordination still need compatible ownership. |
| 10 | [Sources](sources.json) | A: cache marker/checksum, sparse errors and cancellation, replacement, Git and credential handling. ION-18/23/36 remain limited by interactive providers, legacy case-insensitive identities and localized failures respectively. No credential migration or online exercise. |
| 11 | [Configuration](settings.json) and [CLI](source-correctness.json) | A: source priority, empty overrides, per-element target bases, reload invalidation, Rustup proxy identity and nested aliases. Alias metadata now honors the intermediate target directory. |
| 12 | [Diagnostics](output.json) | A: clear stale output in dirty worker, preserve non-summary diagnostics, failed-process context, future-report history and manifest advice. COMP-26 first online lookup and short/full cache presentation remain open. |
| 13 | [Operations](commands.json) | A: install records, clean, GC, fix, new, vendor and lock preservation. R05 write-error recovery is not crash-atomic; R18 needs stable locks outside deleted trees; R23 synchronous providers still lack a bounded cancellation contract. No destructive commands run. |
| 14 | [Utilities](shared.json) | A: cfg operators, package URL decoding, Windows child environment, graph and semver edge cases. ION-29 cooked escape compatibility still unresolved. |
| 15 | [Dispatcher](../cargo_dispatch.rs) | A: distinguish implicit and explicit Rustup provenance, protect child lifetime on abnormal launcher exit and preserve exit status on closed stderr. Nested job assignment is best effort. |
| 16 | [Admission](../cargo_resources.py) | F: keep safety reserves. A: config operands containing equals, inline includes, suppression of directory scan errors, sub-percent CPU allocation floor and mixed cold-limit fairness need Python-owner work. No Python added. |
| 17 | [Publisher](../../install/publish-local-codex.ps1) | A: shared direct-compiler policy preserves explicit wrappers with or without sccache installed. Import-only check preserved a custom wrapper and masked workspace sccache. F: no change to PGO, release, CRT, stack, AVX-512 or linker defaults. |
| 18 | KD4 manifests and build.rs | F: no demonstrated justification for crate splits or dependency upgrades. A: mirror/stamp exclusions can omit staged skills assets or empty directories. No present sample mismatch observed; Python-owner work remains. |
| 19 | KD4 command-analysis, shell-command, conversation and Code Mode | A: share option decoding, include -m and cargo-real, preserve forwarded arguments, distinguish install options and Cargo home layering, and route cargo_workspace receipts through command retention, timeout and projection. Compiled; no live harness replacement or model-time claim. |
| 20 | [Measurement](measurement.json) | A: terminal JSON, log integrity, worker precision, rmeta anchors and unavailable timing samples. COMP-24 remains processor-group scoped. KD4's Python spool recognizer lacks build-started. |

The 89 previously source-patched rows retain their original overlay chain;
the eight platform/workflow exclusions are not Windows passes. The 32
benchmark-only rows remain proposals, not savings. R38 unchanged writes
were already addressed by the editor follow-up. E: no blanket dependency
removal, forced job increase, timestamp shortcut or lower release quality.
The 2026-12-11 follow-ups and the limitations below still apply unless
explicitly superseded here.

### Evidence and populations

- Verified the archive digest, 32 overlays against 161 files plus the
  create-only observation module. This includes five concurrently introduced
  observation overlays, not authored by this audit. Compared 3,050 upstream
  file entries against the prior composed staging tree including symlink
  targets. Final all-static MSVC release SHA-256:
  `ff531206d29217da0683d679023d747bcc4662df47d8eb20736eebc7a614872c`.
  The installed payload had a different hash. Nothing was installed.
- The 102-member metadata graph has 60 direct local non-dev dependents of
  codex-protocol; 81 packages are reachable in reverse from
  codex-utils-absolute-path. These are possible, not guaranteed, rebuilds.
  A final frozen core + Code Mode runtime library check with rustc 1.99.1,
  lld-link and 16 jobs reused 916 of 926 units. Ten checks took 49.91 s
  elapsed, including 41.34 s in the last core unit (C). No script ran.
  An earlier isolated cold command-analysis check had 527 dirty units,
  then 527 fresh. Switching to the expanded script fingerprints required
  56 script executions and 267 dirty units in total in a changing checkout.
  Do not compare these as matched build times.
- Warm frozen command-analysis tree, same dispatcher, empty wrapper
  overrides and identical tree bytes, ABBA four times: 24 rustc probes
  across eight base calls versus zero across eight integrated calls (24
  hits). The final revision also hit all three probes. Tool-inclusive
  medians 528.5 and 524.5 ms overlap; no wall-time speedup inferred.
  For frozen no-deps metadata the initial integrated build regressed.
  Interleaved ABC/BCA/CBA/ACB/BAC/CAB, six per binary, 434,180 bytes
  identical: baseline 198.5 ms, intermediate 217 ms, final 200.5 ms.
  The final change skips the irrelevant member scan and updates a
  deprecated atomic method. Elapsed observations include tool transport,
  not model time. An unchanged check repeat was denied, not counted.
- Of 205 historical check receipts, 153 warm-class and 52 cold-class
  had median resource waits of 112 and 108 ms and median job-tree peak
  commit of 2,512 and 3,548 MiB respectively. These include failures;
  classes are admission labels, not measured cache state. One warm job
  exceeded its reservation without exhausting system commit. No change
  to sizing inferred. No calibrated model cost or A/B compile speed claim.

## Historical disposition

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
