# aHash, BM25, tiktoken-rs, age-core, and allocative audit reconciliation

The five attached reviews were read in full. The tables below track their
153 numbered items against the selected Windows sources. Audit suggestions
are evidence, not build instructions. A documented limitation was not treated
as permission to break compatibility.

The [workspace manifest](../Cargo.toml) automatically selects the local path
patches; the [lockfile](../Cargo.lock) retains their package versions. The
age-core, aHash and allocative_derive code was imported against the previous
lockfile archives and per-file checksums. The checkout-local checksummed mirror
was not edited. The already selected allocative runtime was updated in place,
preserving its separate allocation-accounting changes.

| New path patch | Original crates.io SHA-256 |
| --- | --- |
| [age-core 0.13.0](../../third_party/age-core-0.13.0/) | `4fec8d9af92971545a2b51441bc3d88350efc5ef4b66ab09217fb6837f44c577` |
| [ahash 0.8.12](../../third_party/ahash-0.8.12/) | `5a15f179cd60c4584b8a8c596927aadc462e27f2ca70c04e0071964a73ba7a75` |
| [allocative_derive 0.3.6](../../third_party/allocative_derive-0.3.6/) | `614043c56c1173b800acb007b81fd0cbc0a0d7d717b71ba705fc2230d0760a23` |

## Verified on Windows x64

| Path exercised | Result |
| --- | --- |
| aHash software fallback, runtime RNG and serde | 41 unit tests passed |
| aHash hardware AES/SSSE3, runtime RNG and serde | 58 unit tests passed |
| aHash software fallback, compile-time RNG and serde | 41 unit tests passed |
| aHash doctests, serde-only feature compatibility, no-std portable-atomic selection | 24 doctests passed; both feature checks compiled on the Windows host |
| BM25 all features; no default features | 70 unit and 12 doctests; 28 unit tests, respectively |
| BM25 packaged tokenizer feature matrix | Default 21, language-detection 26, parallelism 21, all features 26. The three new language regression tests failed before their fixes |
| tiktoken-rs all features, including async-openai; no default features | 39 unit and 13 doctests; 32 unit and 13 doctests, respectively |
| tiktoken-rs Cargo package listing | Exactly the four used vocabulary assets; no legacy encoder.json or vocab.bpe |
| KD4 output truncation | Workspace crate built (it has zero tests); isolated execution of its exact tokenizer source with the real local BPE verified count, capped count, projected output, and a 200 KB line |
| age-core with all features; no default features | 35 and 19 unit tests, respectively; one compile-fail doctest in each run. The all-feature run passed real child read/write timeouts, repeatable cancellation, race/unwind cleanup, frame/phase limits, interrupted-phase handling, process exit deadlines, and the graceful subprocess fixture. One child-only helper was invoked by its owning tests rather than as a top-level test |
| age downstream default; plugin feature | 73 and 95 unit tests, respectively; 5 doctests passed per build, 1 existing doctest ignored. A real plugin fixture checked valid and rejected key/label flows. The allocator probe observed zeroed stanza allocations at free after normal drop, error and unwind; it failed against the original source |
| KD4 secrets, selected age and age-core | Actual workspace passphrase round-trip/tamper-rejection test passed; also reproduced with the exact codec in isolation |
| allocative live runtime with all features | 105 unit and 10 doctests passed on the final source snapshot; 3 pre-existing doctest ignores |
| allocative_derive downstream | Both standalone consumers passed, including the renamed no_std consumer, and all six expected invalid-attribute diagnostics matched |
| Windows workspace resolution | Locked, offline Cargo tree selected the local crates. KD4's secrets path does not enable the age plugin feature |

Initial verification was not silently treated as passing: the age-core formatting
trait compile error and duplicate BM25 test module were corrected; fixture
staging was repaired to retain age localization files. The standalone
allocative/codec runs used test-local PDB settings after MSVC linker failures.
The first workspace secrets build was blocked by unrelated image source;
after that source changed independently, the same workspace workload passed.
KDR ledger status was checked for KD4; these report rows have no registered
KDR verification contract. The Windows results above are native Cargo evidence,
not a KDR closure receipt.

## Measurements and unresolved choices

- For exact KD4 token counting, the same release workload ran three times per
  binary in interleaved order: 500 counts per run of 38,700 UTF-8 bytes,
  13,500 tokens. The sample medians were 605 ms at baseline and 523 ms with
  the patch. One patched run took 731 ms. Both binaries passed identical
  projection assertions. This is a narrow workload, not a general speedup
  claim.
- BM25 and age-core checks establish reduced structural work (term probes,
  parser progress, or write calls), not elapsed-time speedups. aHash's
  exhaustive fixtures use compact storage; no peak RSS was measured.
- The user approved bounded Windows plugin defaults and the owned `Stanza`
  migration. Limits can reject previously accepted oversized frames or stalled
  peers. Direct field moves no longer compile; independent copies are still
  the caller’s responsibility.
- Existing standalone BM25 embedding coordinates can collide and are
  architecture-dependent; a portable format needs versioning and migration.
  Exact token identity now applies to the built-in in-memory search.
- GPT-6 tokenizer identity and metadata for omitted model families were
  not inferred. The chat estimate is not a complete provider request count.
- Validation was Windows-only as requested. Windows ARM64, 32-bit Windows,
  and exact older compiler floors were not available. No full KD4 suite was run.

aHash performance notes (not proven defects): P-A retains the shared seed
counter; no concurrent map-creation benchmark justifies a redesign. P-B
removes the nested allocation for the default seed source; racing cold
initializers can still duplicate setup work. P-C keeps compile-time AES
selection: runtime CPU dispatch was not adopted without deployment evidence.

## aHash

Source: `ahash_0.8.12_correctness_performance_review.txt` (read in full).

| ID | Report finding | Disposition |
| --- | --- | --- |
| 01 | PARTIAL OR REPEATED EXPLICIT SEEDS PERMIT FALLBACK COLLISION FAMILIES | Mix all four explicit seed words before deriving keys; deterministic output is not a versioned format. |
| 02 | DEGENERATE FINALIZATION MULTIPLIERS ERASE INPUT DEPENDENCE | Use the odd per-state finalization multiplier; fallback regressions exercise both halves of the input. |
| 03 | SPECIALIZED hash_one CHANGES WITH OWNERSHIP AND REFERENCE DEPTH | Use the same Hash and build-hasher path for owned and borrowed values; no nightly specialization. |
| 04 | AHashMap INCORRECTLY CLAIMS UNWIND SAFETY FOR ARBITRARY BUILDERS | Remove the unconditional map UnwindSafe implementation; let the compiler derive the auto trait from the fields. |
| 05 | set_random_source REPORTS THE WRONG FAILURE REASON | Distinguish the incumbent default source from a custom source; test both outcomes and concurrent attempts with fresh local once cells. |
| 06 | ARM BARE-METAL SEED INCREMENT LOSES UPDATES UNDER REENTRANCY | Use an atomic add instead of split load/store. Reentrant bare-metal execution was not available. |
| 07 | std + serde WITHOUT A RANDOMNESS MODE CANNOT TYPE-CHECK | Gate collection deserialization on an available default seed mode; serialization stays available. |
| 08 | ARM BARE-METAL runtime-rng USES AN UNAVAILABLE OnceBox | Separate fixed-seed caching from source installation and wire the portable atomic feature. Actual bare-metal RNG needs a provider and target. |
| 09 | THE DECLARED RUST 1.60 REQUIREMENT IS FALSE FOR DEFAULT FEATURES | Declare the fork’s Rust 1.72 floor. Native verification used installed Rust 1.100.1, not exactly 1.72. |
| 10 | THE UNSTABLE-FEATURE PROBE CHECKS THE WRONG NAME | Remove the unreliable compiler probe with specialization. |
| 11 | INCOMPLETE CFG DECLARATIONS BREAK STRICT PRIMARY-CRATE BUILDS | Declare the remaining custom cfg values and compile with unexpected_cfgs denied. |
| 12 | RISC-V ARCHITECTURE TYPO SELECTS THE WRONG MULTIPLICATION PATH | Correct RISC-V cfg spelling; not executed on RISC-V. |
| 13 | MODERN STABLE AArch64 CANNOT SELECT THE IMPLEMENTED AES BACKEND | Use stable AArch64 AES intrinsics when the target enables AES; the native Windows matrix tested x64 AES, not AArch64. |
| 14 | IN-PLACE MAP DESERIALIZATION CAPS ENTRIES, NOT SPECULATIVE BYTES | Cap speculative map reservation by entry count and inline bytes; malformed-map regression uses a large inline value. |
| 15 | ORDINARY QUALITY TESTS RETAIN ENORMOUS ALLOCATION-HEAVY CORPORA | Replace allocation-heavy exhaustive fixtures with compact equivalents; no elapsed or peak-RSS claim. |
| 16 | BYTE-INFLUENCE TEST USES THE WRONG BASELINE TYPE | Use a same-type baseline for byte-influence checks. |
| 17 | THE ALL-BYTES TEST ACCIDENTALLY USES Vec<i32> | Exercise bytes, not inferred i32s, with the all-bytes fixture. |
| 18 | SPECIALIZATION TESTS BYPASS DISPATCH AND USE INVALID ORACLES | Replace specialized dispatch oracles with public-path consistency tests. |
| 19 | AES TEST USES THE WRONG SECOND-ROUND KEY | Correct the second-round key in the AES test fixture. |
| 20 | MAP OPERATION DOCTESTS EXERCISE THE STANDARD MAP, NOT THE WRAPPER | Run map doctests against AHashMap rather than std’s map. |
| 21 | RANDOMNESS DOCUMENTATION DISAGREES WITH THE IMPLEMENTATION | Document RNG precedence, deterministic/fixed seed modes and serde feature requirements. |
| 22 | CONDITIONAL RISK: AHasher DEBUG OUTPUT EXPOSES HASH KEY MATERIAL | Redact hasher Debug state; no claim that aHash is a cryptographic hash. |

## BM25

Source: `bm25_correctness_performance_audit.txt` (read in full).

| ID | Report finding | Disposition |
| --- | --- | --- |
| C01 | Hash collisions are treated as token equality | Exact built-in in-memory token identity; preserve custom coalescing and public embedding IDs. The legacy standalone coordinates still admit collisions. |
| C02 | ASCII transliteration precedes native-language stemming | Stem native script before transliteration. |
| C03 | Stopwords and input tokens use different canonicalization rules | Use identical canonicalization for token and stopword keys. |
| C04 | Duplicate document IDs distort the fitted average before indexing starts | Fit from the last document for each duplicate ID. |
| C05 | Changing the tokenizer after fitting leaves statistics from the old one | Fit using the final tokenizer, unless the average was explicitly overridden. |
| C06 | Parameter handling permits invalid or overflowing scoring arithmetic | Normalize invalid parameters and use wide arithmetic for finite extreme cases. |
| C07 | matches() returns scores that violate its documented positive-score contract | Return only finite, positive matches. |
| C08 | NaN scores make the sorting comparator inconsistent | Use a total score ordering. |
| C09 | f32 IDF arithmetic loses positive weights for very common terms | Compute IDF with f64 ln_1p. |
| C10 | avgdl() can return a value different from the one actually used | Return the effective average. |
| C11 | Generated corpus IDs silently wrap after the u32 range | Check generated u32 IDs instead of wrapping. |
| C12 | Term-frequency counts infer a signed 32-bit integer | Count occurrences with usize. |
| C13 | Turkish casing is inconsistent when ASCII normalization is disabled | Preserve Turkish dotted/dotless casing without ASCII normalization. |
| A01 | Two generic-looking trait implementations apply only to u32 | Generic Display and DerefMut with the required bounds only. |
| A02 | Single-threaded builders unnecessarily require Sync tokenizers | Sequential fitting works with non-Sync tokenizers. With parallelism enabled, the parallel search build alone requires Sync; build_sequential supports non-Sync tokenizers in that feature build. |
| A03 | The public default-tokenizer builder cannot be named by downstream code | Re-export and document DefaultTokenizerBuilder. |
| A04 | Derived Default unnecessarily constrains Scorer's generic types | Manual Default adds no constraints on empty map keys. |
| T01 | Unit tests do not compile without the default tokenizer feature | Run the no-default-feature test build. |
| T02 | The package excludes fixtures and baselines used by included unit tests | Replace missing external fixtures and snapshots with self-contained tests. |
| T03 | File-not-found test depends on a Unix error message | Remove the obsolete OS-message assertion with the file-based fixture loader. |
| T04 | Hard-coded hash tests and exchanged embeddings depend on platform details | Keep Windows golden coordinates. Portable interchange needs a versioned format and migration; existing IDs are not reinterpreted. |
| P01 | Scoring repeatedly scans complete candidate document embeddings | Index per-document weights for lookups instead of scanning complete document vectors. |
| P02 | Identical IDFs and logarithms are recomputed inside the candidate loop | Compute IDF once per unique live query term. |
| P03 | The requested result limit is applied after full scoring and sorting | Select bounded top-k before sorting survivors; still score all relevant candidates. |
| P04 | A zero result limit or empty engine still performs query preparation | Return before tokenizing a zero-limit query or searching an empty index. |
| P05 | Document embeddings store and process repeated copies of each dimension | Store unique weights inside the index; preserve the public occurrence vector. |
| P06 | Queries calculate unused document weights and repeat identical posting work | Skip query document weights and repeated posting scans; retain ordered additions for repeated terms. |
| P07 | Deletions permanently retain empty vocabulary entries and posting storage | Reclaim empty posting sets; no periodic shrink policy without churn data. |
| P08 | Detect mode repeatedly retrieves an owned stopword dictionary | Borrow shared stopword dictionaries. |
| P09 | Stopword caching can churn or duplicate cold initialization | Initialize once per language and normalization mode, without eviction. |
| P10 | Building from documents tokenizes the full corpus twice | Analyze each surviving corpus document once. |
| P11 | String document IDs are copied throughout the inverted index | Use compact posting handles. The 1,000-term fixture observed two document ID clones on insert and none for borrowed ranking. |
| P12 | Every document read and iteration item clones the full contents | Provide borrowed access, iteration and ranking alongside owned APIs. |
| P13 | Tokenization makes avoidable copies of already-owned stem results | Move already-owned stem output. |
| P14 | Bulk construction ignores known sizes and builds temporary corpus vectors | Reserve by the final corpus size and avoid fit-only corpus views. |
| P15 | Replacing unchanged documents performs a full reindex | Apply posting deltas. Do not skip identical-text analysis: an existing stateful tokenizer can change its output. |
| P16 | Unused development dependencies add avoidable test-build work | Remove unused dev dependencies while preserving optional production Rayon. |
| P17 | Detect still runs when no enabled operation uses its result | Skip language detection when no enabled operation needs it. |
| P18 | Tokenizer snapshot helpers rebuild a fixed tokenizer for each recipe | Reuse one configured tokenizer for each fixture corpus. |
| L01 | Average document length remains fixed after updates/removals | Average remains fixed after mutation; changing it would require reweighting indexed documents. |
| L02 | Equal-score order is not stable | Equal-score order remains unspecified. |
| L03 | Query embedding values do not control query boosts | Query weights are ignored; occurrences still contribute. |
| L04 | Conflicting duplicate document coordinates have first-entry semantics | First duplicate document-coordinate weight wins. |
| L05 | Detect supports a subset and chooses analysis independently for each input | Keep per-input language selection and the documented supported-language subset. |
| L06 | The parallelism feature parallelizes fitting, not all indexing/search work | Rayon parallelizes corpus analysis, not postings or retrieval. |
| L07 | Lossy normalization and Unicode segmentation are deliberate policies | Keep documented lossy normalization and Unicode segmentation. |

## tiktoken-rs

Source: `tokenizer_correctness_performance_audit.txt` (read in full).

| ID | Report finding | Disposition |
| --- | --- | --- |
| C01 | Per-token string splitting silently corrupts valid Unicode | Split on original byte spans; group at valid UTF-8 boundaries for strings. |
| C02 | The unstable-token API commits an invalid stable prefix around CRLF | Retain trailing whitespace that can resegment with CRLF. |
| C03 | Partial allowed special tokens are incorrectly declared stable | Retain registered/allowed partial-special prefixes and their regex context. |
| C04 | Harmony omits an upstream special-token alias | Encode the Harmony alias while preserving canonical decode. |
| C05 | Several recognized models receive incorrect context limits | Correct supported model limits and distinguish published limits from estimates. |
| C06 | GPT-6 context support is disconnected from tokenizer support | GPT-6 limits are supported; tokenizer mapping remains unknown rather than guessed. |
| C07 | Chat counts can overflow their signed 32-bit accumulator | Use checked usize accounting. |
| C08 | An empty registered special token creates a non-terminating encode | Reject empty specials and bypass empty special tables. |
| C09 | Special-token ID collisions and aliases lack a safe decoding policy | Reject ordinary/special rank collisions and define deterministic alias decoding. |
| C10 | Custom encoders can pass construction without required byte tokens | Return checked missing-byte errors without rejecting sparse maps that can encode the actual input. |
| C11 | Duplicate ordinary IDs panic in a fallible constructor | Fail construction on duplicate ordinary IDs. |
| C12 | Rank::MAX is accepted although the algorithms reserve it as a sentinel | Reject the reserved sentinel. |
| C13 | A custom regex can silently discard unmatched input | Reject regex gaps. |
| C14 | A custom zero-width ordinary regex can panic in byte_pair_encode | Reject zero-width patterns and matches. |
| C15 | Overlapping custom special spellings can hide an allowed token | Honor the longest allowed match at the leftmost matching position and advance on UTF-8 boundaries. |
| C16 | The public native split-decoder panics on an unknown token ID | Add checked borrowed decoding. The legacy infallible iterator still documents its panic contract. |
| C17 | Public byte_pair_split panics for empty and one-byte inputs | Handle empty and singleton split inputs. |
| C18 | Regex failures are converted into panics in convenience and visitor paths | Propagate regex failures through checked encoding, counting and splitting variants; retain compatible infallible APIs. |
| C19 | Thread selection relies on an undocumented ThreadId representation | Hash the opaque thread ID without assumptions about its representation. |
| L01 | User text is always interpreted with every special token enabled | Count message text literally by default; preserve explicit raw special-aware encoding. |
| L02 | "Maximum completion tokens" means headroom, without model output limits | Separate chat estimates, capped budgets, and legacy headroom. |
| L03 | Broad prefixes turn inferred family membership into authoritative limits | Separate published model limits from family inference. |
| L04 | Context metadata supports only part of the recognized tokenizer catalog | Document metadata coverage; no speculative entries. |
| L05 | Chat support is checked by tokenizer family instead of model capability | Template counting is not an endpoint capability check. |
| L06 | One chat/tool heuristic cannot provide a complete request count | Tools, hidden templates and server accounting remain outside this estimate. |
| L07 | Non-text content is omitted from the "maximum" budget calculation | Checked async budget rejects unsupported non-text inputs rather than undercounting them. |
| L08 | Flattening content arrays loses boundaries and refusal information | Borrow text parts and count both refusal fields without flattening boundaries; the legacy owned conversion remains explicitly lossy. |
| L09 | The historical 0301 framing exception uses an unnormalized model name | Share normalized base IDs across lookup and chat framing. |
| P01 | Counting constructs the complete token list and discards it | Count via the shared sink without building a token vector. |
| P02 | Special handling rebuilds sets and performs avoidable searches | Add allow-all and no-special fast paths. |
| P03 | Public byte_pair_split still has quadratic merge work on long pieces | Share the heap-based long-piece merge algorithm and preserve ties. |
| P04 | Long regex pieces allocate large per-byte state even when no merge exists | Skip per-byte merge state for no-merge pieces. |
| P05 | Unstable completion enumeration repeatedly scans and retokenizes candidates | Keep the completion correctness fix; further enumeration optimization deferred without a representative workload. |
| P06 | Every constructor clones each freshly decoded vocabulary token | Move decoded vocabulary bytes. |
| P07 | Fixed-size vocabulary maps grow through repeated reallocations | Reserve fixed dictionary capacities. |
| P08 | Construction duplicates vocabulary bytes and eagerly builds the completion index | No constructor storage redesign without heap and latency data. |
| P09 | Related singleton variants duplicate identical ordinary dictionaries | No dictionary sharing across variants without lifecycle and memory evidence. |
| P10 | Cloning CoreBPE deep-copies large immutable state | No shared CoreBPE clone representation adopted without a demonstrated clone workload. |
| P11 | The fixed 128-way regex pool trades eager objects for possible contention | Retain the regex shard count; no throughput/contention evidence to choose a new default. |
| P12 | Generic encoding first creates u32 tokens, then converts the entire vector | Convert generic ranks at the sink. |
| P13 | String-splitting iterators are eager and repeatedly copy token bytes | Borrow original byte slices and avoid per-token decoder copies; boundary discovery remains eager. |
| P14 | The async-openai adapter copies complete histories before counting | Count async-openai text from borrowed messages. |
| P15 | Byte-edge counting performs unnecessary decoder lookups for interior tokens | Use actual source spans instead of interior decode lookups. |
| P16 | The visitor still allocates an output vector for every BPE-split piece | Emit tokens directly to the sink, without each piece’s token vector. |
| P17 | Decoding reserves only two bytes per token even for long-token workloads | Keep decode capacity heuristic absent a representative decode workload. |
| P18 | Two unused legacy assets can increase the distributed source-package size | Package four active .tiktoken files; leave historical assets out of the archive. |
| P19 | Saturating budget helpers tokenize all excess text after the result is known | Do not skip validation of excess text to implement saturation. |
| V01 | The "singleton matches fresh BPE" test compares the same singleton twice | Compare independent constructor and singleton results. |
| V02 | The supplied tests do not guard the consequential boundaries above | Exercise canonical vocabulary, custom encoding, Unicode, async modality and budget boundaries. |

## age-core

Source: `age_core_correctness_performance_review.txt` (read in full).

| ID | Report finding | Disposition |
| --- | --- | --- |
| 01 | MULTILINE RECEIVE HAS QUADRATIC PARSING WORK | Parse frames incrementally; test multi-chunk input and preserved following frames. |
| 02 | SERIALIZATION FAILS ON VALID SHORT WRITES AND INTERRUPTIONS | Use write_all and test short writes and Interrupted. |
| 03 | UNCHECKED TAGS AND ARGUMENTS CAN CHANGE MESSAGE FRAMING | Validate fields before writing any bytes, including nested and reply metadata. |
| 04 | CHILD PROCESSES ARE NOT RETAINED, WAITED ON, OR REAPED | Retain and reap the direct child; test graceful exit/status, ordinary drop, explicit cancellation, EOF and protocol errors. |
| 05 | EXECUTABLE CANONICALIZATION BREAKS NAME-DISPATCHING PLUGINS | Preserve executable alias identity; Windows fixture ran with aliases enabled. |
| 06 | FRAME AND PHASE RESOURCE CONSUMPTION IS UNBOUNDED | Enforce 64 KiB per header, 16 MiB decoded per body, and 64 MiB or 4,096 frames per phase, whichever is reached first. Owned Windows child reads and writes have a 120-second idle deadline; tests used shorter deadlines on disposable children. |
| 07 | ZEROIZATION REPEATEDLY WIPES THE LARGEST RETAINED ALLOCATION | Do not repeatedly wipe the largest retained allocation after an unrelated large frame. |
| 08 | OUTPUT IS SPLIT INTO MANY SMALL UNBUFFERED WRITES | Coalesce and flush output; the write-count fixture passed. No elapsed-time claim. |
| 09 | IGNORED COMMANDS STILL PAY FOR OWNERSHIP AND BODY DECODING | Validate canonical ignored frames without materializing or decoding their payloads. |
| 10 | UNUSED ASYNC SERIALIZATION FEATURES ADD A DEPENDENCY TREE | age-core no longer requests async serialization itself; age still does, so the KD4 build graph does not shrink on this path. |
| 11 | RECEIVE-STRING WIPING DOES NOT COVER ALL SECRET-BEARING COPIES | Zeroize owned Stanza fields on drop, retain redacted Debug, and migrate age consumers. Borrow secret payloads or transfer them into zeroizing destinations. Independent copies remain the caller’s responsibility. |
| 12 | DEBUG LOGGING ERRORS CAN ABORT OTHERWISE SUCCESSFUL TRANSPORT | Diagnostic write failure does not abort successful plugin transport; no deadline guarantee for blocked sinks. |
| 13 | VERY LARGE ENCRYPTION INPUTS CAN REACH AN UNDOCUMENTED SIZE PANIC | Preflight and document the AEAD length limit; no huge allocation in the test. |
| 14 | NORMAL BUILDS ENABLE MORE HPKE ALGORITHMS THAN SOME CONSUMERS NEED | Keep the KEM families: the selected age consumer uses X-Wing, P-256 and hybrids. |

## allocative and allocative_derive

Source: `allocative_correctness_performance_review (2).txt` (read in full).

| ID | Report finding | Disposition |
| --- | --- | --- |
| C01 | Re-exported ctor attribute generates an unresolved direct dependency | Resolve the re-exported constructor without a downstream direct ctor dependency. |
| C02 | Generated locals and field patterns capture caller names | Hygienic named/tuple bindings and callback paths. |
| C03 | Const-generic defaults are copied into an impl where they are forbidden | Strip const-generic defaults from the impl parameters. |
| C04 | Fixed generated method lifetimes shadow valid input lifetimes | Select non-shadowing generated lifetimes. |
| C05 | Custom field visitors accidentally require a Sized field | Use runtime size for custom unsized fields. |
| C06 | Skipped packed fields are still bound by reference | Do not borrow skipped packed fields. |
| C07 | Generated library paths depend on caller naming and scope | Resolve the runtime path under dependency renaming and caller shadowing. |
| C08 | Lowercased root helper names collide for distinct legal statics | Anonymous helper scope avoids case and caller-name collisions. |
| C09 | A raw static identifier causes a procedural-macro panic | Raw static identifiers register without panicking. |
| C10 | The source's compiler floor is absent from package metadata | Declare Rust 1.88 for runtime and derive. x64 Rust 1.91 tested the standalone fork; exact 1.88 is not installed. |
| D01 | Recognized derive options are silently ignored in unsupported positions | Report invalid option placements. |
| D02 | The root macro silently discards every supplied argument | Reject arguments to the root macro. |
| D03 | The feature comment says integrations are on by default; they are off | Document empty default features without enabling optional integrations. |
| P01 | The build script uses unnecessarily broad file-change detection | Narrow build-script invalidation: one baseline compiler probe versus none after an unrelated edit; a toolchain change still re-probes. |
| P02 | Macro expansion constructs keys and syntax that it immediately discards | Avoid unused keys, bindings and duplicate bound parsing; no compilation speedup claimed. |
| L01 | Unit enum variants lose variant-specific attribution | Keep unit enum variant attribution unchanged. |
| L02 | Automatic generic bounds can be unnecessarily restrictive | Keep generic-bound policy with documented override; automatic inference is intentionally conservative. |
| L03 | Global-root registration has eager startup work | Retain eager startup registration to keep root discovery automatic. |
| L04 | Compiler-channel probing has robustness assumptions | Read RUSTC as an OS string; retain stable/nightly channel detection and the live fork’s additional cfg behavior. |
| T01 | The only supplied runtime assertion does nothing on non-64-bit targets | Use the actual layout rather than skipping the assertion on non-64-bit targets; 32-bit execution unavailable. |
| T02 | Compile fixtures do not verify traversal behavior | Verify real callback invocation, DST byte attribution and skipped traversal. |
| T03 | Tests inside the runtime crate conceal downstream name resolution | Independent normal, renamed no_std and negative downstream fixtures. |
