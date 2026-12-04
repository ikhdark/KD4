# Dependency audit disposition — 2026-12-03

Scope: the five supplied AES, AEAD and age reports. Results below distinguish
verified source defects from conditional findings and optimization proposals.
Commands and measurements are for Windows x86-64; versions are the locked
versions, not an upgrade to a different API generation.

| Report | Finding(s) | Disposition |
| --- | --- | --- |
| `aes_0_9_4_correctness_performance_audit.txt` | C-01 | AES round keys are serialized as byte columns, including the big-endian SubWord path. The host-independent FIPS schedule test covers all three key sizes. ARM instruction execution was not available on this host. |
| Same | C-02, P-01, O-03 | Construction, conversion, execution, hazmat and the public acceleration query now share backend selection. YMM-only VAES no longer requires ZMM; selector tests cover missing CPU or OS prerequisites and AArch64 byte serialization is tested separately. |
| Same | P-02 | Both VAES widths now batch eligible tail blocks for encrypt and decrypt without padding or writing to adjacent blocks. |
| Same | O-01, O-02, O-04 | Repeated key widening, 32-bit register constraints and the alternate prefix-XOR sequence were examined. No persistent key-cache layout change, widening of 32-bit batches or key-schedule rewrite was justified. |
| Same | D-01, D-02 and stale MSRV heading | Corrected documentation; no new minimum-version guarantee. |
| `aes_correctness_performance_audit.txt` | P1 | VAES occurrences share the P-02 fix; AES-NI/AArch64 scalar tails and the soft backend's small residuals were examined and not changed without evidence of a net gain. |
| Same | P2, C1, C2 | No persistent widened-key cache, soft hazmat kernel rewrite or larger 32-bit batch; these were proposals with no measured preservation case. |
| Same | D1–D4 | Corrected batching, width, byte-offset and target-feature documentation. |
| `aead_0.5.2_correctness_performance_audit.txt` | 01–02 | Bounded-buffer capacity is checked before cipher dispatch. An attempted encryption error retires the STREAM encryptor; decryption retry preserves position. LE31 rejects out-of-range counters before using the buffer or copying an allocating payload. Both STREAM layouts reserve the last counter for finalization. |
| Same | 03–04 | Restored object-safe stateless and mutable detached calls. Mutable combined methods retain their existing generic override signatures; making those same names callable through `dyn` would break implementors. |
| Same | 05–09, U1 | Construction from an initialized cipher does not require `KeyInit`; dev feature enables allocation; exported macros use crate-relative and fully qualified names and reject empty corpora and non-singleton flags. |
| Same | 10–12, Q1–Q2 | Fixed examples and contracts for combined framing, tag length, retry and finalization. |
| Same | P1A, P1B, P2, P3 | Invalid LE31 positions now preflight before allocation. Kept the combined adapter dispatch and borrowed-to-owned semantics; no short-input generic precheck, speculative reservation or shrinking change. |
| `aead_correctness_performance_audit.txt` | F01, F05 | Prefix and postfix default wrappers reserve tag capacity before encryption, restore length on error, and only move prefix ciphertext after success. No guarantee to undo arbitrary cipher writes. |
| Same | F02, F03, F06 | Dev helpers cover detached negatives in both layouts, both in-place and separate output, reject empty corpora and detect incomplete writes. |
| Same | F04, F07, F08 | Kept valid combined overrides and `BytesMut` view/capacity behavior. The selected AEAD 0.6.1 consumers are postfix or detached; no measured benefit justified changing the remaining wrapper/view behavior. |
| Same | F09–F11, L01–L02 | Corrected examples and documented dispatch, layout, exact tag size and buffer/rollback limits. |
| `age_metadata_correctness_performance_review.txt` | F1 | KD4 resolves `curve25519-dalek 5.1.0` through HPKE/X25519; the standalone age lock also resolves the fixed release. The report's 5.0.0 result refers to older metadata. |
| Same | F2–F3 | Published archive and local path package have all four roots and fixtures. The report's reduced checksum inventory was not the full package. The vector suite needs `cli-common` as well as its other required features; verified the real runner, not a zero-test target. Library defaults unchanged. |
| Same | P1–P5 | Checked graph and uses: futures appears through other consumers as well; pin projection is used by optional I/O implementations; HPKE changes affect supported algorithms; localization is used by the error/UI surfaces; macro/error versions come from different owning crates. No measured build/runtime gain or preservation proof supported narrowing or dropping these dependencies. |

## Windows verification

- AEAD 0.5.2: 9, 10 and 13 unit tests across no-default STREAM, default
  STREAM and all-features runs, respectively, plus 2 all-feature doctests.
  A renamed external dependency tested the real macro on editions 2018 and
  2021 with one valid vector and three expected fixture rejections per edition.
- AEAD 0.6.1: 14 all-feature tests against the original locked Blobby 0.4.0,
  2 doctests, and 3 fixed-capacity tests with no default features or allocation.
- AES: release all-feature suite passed with native VAES512 and both software
  variants. Isolated additional runs used VAES256 and AES-NI only after checking
  the host could execute the selected instructions. These do not replace an
  ARM hardware test.
- Age: 73 default and 60 no-default unit tests, the vector runner, all 572
  testkit cases, and 25 parser/throughput benchmark smoke cases. The smoke runs
  confirm workloads execute; they do not measure speed.
- Consumer checks passed: `crypto_box` prefix-framing round trip, Clatter
  AES-GCM encryption/decryption with correct and incorrect AAD, and the actual
  `codex-secrets` local-age backend saving, reopening and removing a synthetic
  secret in a disposable home without touching the system keyring. The workspace
  graph selected the audited path patches; the isolated workspace used
  matching crypto dependency versions and source identities.
- KDR status found no registered unresolved conditions for the four path
  packages; status itself is not behavioral verification.

AES measured on one Windows x86-64 VAES512 host against an authenticated
upstream 0.9.4 release with the same resolved dependencies and compiler.
Seven alternating pairs, pinned to one logical CPU, used AES-128, 120,000
calls per sample, both directions and in-place/separate buffers. Median
candidate/baseline time ratios across the four operations:

| Blocks per call | Ratio range |
| ---: | ---: |
| 1 | 0.20–1.14 |
| 2 | 0.90–1.09 |
| 4 | 0.98–1.04 |
| 8 | 0.88–0.94 |
| 16 | 0.63–0.68 |
| 29–31 | 0.42–0.48 |
| 63 | 0.30–0.33 |
| 64–65 | 1.01–1.07 |
| 100 | 0.70–0.77 |
| 128–256 | 0.98–1.02 |

Small in-place cases were about 1 ns slower per call in this measurement;
single-block separate-output calls were faster. No general end-to-end
performance claim is made. A lazy widened-key prototype lost on several
common partial lengths and was not adopted.
