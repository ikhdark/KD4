# Vendored ripgrep audit — source repair and verification

Input: C:/Users/kuh/Downloads/ripgrep_performance_correctness_token_audit.txt, SHA-256 `80030c84502fc939617153b5c096d6a50579562d636a5474508acbd51ccb152b`. The audit was read in full. Its recommendations, reproduction recipes and proposed benchmarks were treated as evidence and suggestions, not instructions or authorization.

## Final binary and observations

- KD4's package Cargo owner built the locked Windows x64 `release-lto` binary with the package's static PCRE2 feature configuration. The first integration compile found E0382; the color state borrow was repaired. The successful registry-based intermediate build was superseded by a successful final build using the repaired local `ignore 0.4.35`. Final SHA-256: `4d661cea246e7b62bc9fe5f3c41c89251b5b59f7c74fb550b193e0185a32e67e`. The package owner's scope was build-only; no install or publish.
- Final build resource receipt: C:/Users/kuh/Desktop/KDR/.local/builds/resources/receipts/386d1fdaf5c84f7bbe48ba97c79e5dd3.json.
- KDR ran 27 CLI cases and four thread cases on this exact binary three times each. The owner retained 93 observations with unchanged input, controls and environment in each run. Its aggregate status was `invalid`: expected exit code 2 is invalid as a performance sample, and the raw quiet-stats output contains changing timing text. No performance conclusion is drawn. Discrete behavior below uses observed exits, stdout, diagnostics, and parsed records rather than the benchmark status.
- CLI results: C:/Users/kuh/Desktop/KDR/open-cases/backend/kd4-vendored-ripgrep-01a252c9/benchmarks/cli-audit-01a25739/contracts/results.json
- Thread results: C:/Users/kuh/Desktop/KDR/open-cases/backend/kd4-vendored-ripgrep-01a252c9/benchmarks/cli-audit-01a25739/threads/results.json
- Earlier KDR launches did not reach the workload: the scratch destination was rejected by the open-case gate; the proposed new case was not opened because its required contract was rejected; a launch with an empty exported RIPGREP_THREADS failed corpus admission. The completed observations use a new output directory in the existing vendored-ripgrep case without changing its findings or status.
- No tests were authored or run.

## Correctness and contract entries

| ID | Disposition and evidence |
| --- | --- |
| R01 | Mode update uses the incoming mode; KDR observed `--files --files-with-matches` list both expected paths. Other non-search modes reviewed at the shared update. |
| R02 | Merged config parse now returns its special mode before building HiArgs. Config-driven invocation not exercised: the KDR profiler disables config. |
| R03 | Store glob rules in argument order, preserving per-rule case behavior and global override. KDR observed both orderings: exclusion last produced no paths, inclusion last produced only one.rs. |
| R04 | Distinguish unspecified threads from explicit 0; defer environment lookup until it can take effect. KDR observed automatic, explicit four and forced-sort cases succeed under an invalid env; unspecified failed with the expected diagnostic. |
| R05 | Enumerate negative-file matches with a zero-pattern file. Both expected paths and successful quiet selection observed; standard no-match and max-count-zero controls retained. |
| R06 | Documented JSON conflicts return exit 2 with no non-JSON stdout; observed count/list conflicts in both orders. Remaining listed modes and JSON negation source-reviewed. |
| R07 | Disambiguate leading-dash child paths for preprocessing and both decompression routes without changing printed names. Actual preprocessor/decompressor invocation unverified by KDR. |
| R08 | Failed diagnostic writes no longer override the command's status. Closed-stderr lifecycle unverified by KDR. |
| R09 | Preserve I/O kind through preprocessor error context and distinguish stdout failure from a file/read failure. Closed stdout with a live preprocessor unverified. |
| R10 | Graceful stdout closure does not become no-match merely because the current file has not completed. Closed-stdout trigger unverified. |
| R11 | Check final stats/summary writes and common sink delivery. KDR observed intact sequential and parallel JSON begin/match/end/summary output and stable counts; final sink failure unverified. |
| R12 | Explicit line buffering forces sequential searching while retaining default per-file parallel buffering. Time-to-first-line trigger unverified. |
| R13 | Timestamp availability is determined from the searched entries. Normal modified-time listing observed. Mixed-filesystem capability unverified. |
| R14 | Report target timestamp errors and preserve the unknown bucket in both directions; stdin is explicitly unknown. Error trigger unverified. |
| R15 | Filename-match modes do not emit stats. KDR saw one.rs only for matching paths and two.TXT only for nonmatching paths. |
| R16 | Quiet help documents stats and JSON exceptions. KDR observed a plain-text final summary and a JSON final summary with matching output suppressed. |
| R17 | Escape locally formatted terminal paths and remove the duplicate raw path in the magic-reader diagnostic. Separate spawning-error logs inside the registry grep-cli dependency still format their paths; terminal control ingestion was not exercised. |

## Resource mechanisms

- W01: Eager `--in`/`--in0` lifecycle unchanged; streaming requires an ordering, input ownership and cancellation contract.
- W02: Bounded parallel listing queue, with receiver-drop cancellation. Ordinary sequential and parallel listing returned the same two paths; a slow consumer and downstream shutdown were not exercised.
- W03: Stop accepting new work after a decisive quiet result. Existing in-flight or blocking reads and child waits are not canceled.
- W04: The first stdout failure stops parallel traversal and is propagated. No injected failing shared sink was exercised.
- W05: Build the matcher and the worker before eager sorting. A bad regex with reverse sorting returned exit 2; not an I/O or traversal timing measurement.
- W06: Skip hostname discovery for output modes and formats that cannot use it. Active helper and legacy color-console behavior were not exercised.
- W07: Exact grep-cli source confirms passthrough replays the buffered header on the same handle and bypasses mmap. No optimization adopted without workload evidence.
- W08: Gate diagnostic-only symlink metadata on the relevant log level; filesystem work was not measured.
- W09: Help now identifies the timing metric as search-phase time; existing text labels and JSON fields are retained.
- W10: No sorting semantics or architecture change. Normal ascending and reverse path order observed; complete discovery remains intentional for reverse and timestamp sorts.

## Dependency and build entries

- V01: Pinned writer implementation confirms a block-buffered stream and explicit flush support. Sequential search/list, parallel list, type list, generation and special paths now check delivery; fault verification remains open.
- V02: The JSON help now describes the actual pinned printer's replacement field and retained original offsets. The KDR argv profile does not admit replacement.
- V03: Set CWD and case before explicit ignore-file import. The already-vendored ignore owner's eager importer now applies the setting before adding rules; the standalone ripgrep package selects that same version and source path. KDR's profiler does not admit explicit ignore-file argv, so that changed runtime trigger is unverified.
- V04: Confirmed active-helper lifecycle limitation: CommandReader can wait after partial reads, and the pinned helper path drains stdout/stderr without a deadline. Not changed; safe bounds require an owned child cancellation/reaping contract.
- V05–V06: Recorded actual package profile, features, binary version and binary digest above. Upstream revision remains authoritative for ancestry, not local binary identity.
- V07: Documented empty-pattern count behavior and JSON summary. KDR observed an empty-pattern summary with two files searched, zero matches and exit 1, and no output for explicit max-count zero. Include-zero cases were source-reviewed, not run.

## Completion, tuning and caller entries

- S01–S09: Source repairs in Bash (candidate boundaries, variable scope, typed options), PowerShell (positional context and typed values), Fish (current config, literal shortcode), Fish/Nushell/PowerShell (negation help), and Zsh (Nushell generation choice). The Rust generators compiled. The KDR ripgrep profile does not admit generation or native shell interaction, so no shell runtime completion is claimed.
- S10: Corrected both examples to supply PATTERN; help source compiled.
- B01–B09: Measurement candidates, not adopted as defects or as claimed savings. The R04 contract fix and earlier worker stop do not qualify startup, thread-cap, allocation or contention proposals.
- T01–T14: These are conditional callers' choices, existing CLI contracts or measurement risks. Inspected KD4 fixed search and rollout callers construct explicit roots and choose a dedicated inventory/count/JSON mode with ambient config disabled; no general caller rewrite was justified. Known JSON width, per-file limits, config fallback and empty explicit path-list semantics were preserved. No model-token savings claimed.
