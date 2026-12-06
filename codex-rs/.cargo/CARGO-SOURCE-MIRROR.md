# Checkout-local Cargo source mirror

This checkout can resolve the complete locked third-party graph from
[`third_party/cargo-vendor`](../../third_party/cargo-vendor/). Each external
package has a versioned directory and a Cargo checksum manifest. Cargo uses
the mirror automatically through `cargo-vendor.local.toml` when that file is
present; checkouts without the local file retain their normal registry and Git
configuration. Both the mirror and the generated configuration stay out of Git.
KDR's native launcher also uses this file when present. Without it, KDR still
runs Cargo offline and resolves dependencies from the existing Cargo cache.

Existing path-based KD4 patches and forks still use their original paths.
Both pinned Rustix versions are path patches so Cargo can resolve its
full lockfile without `linux-raw-sys`. Their Windows source is unchanged.
The relay generator uses the Windows protoc package directly.
`Cargo.lock` continues to record the upstream revisions and archive checksums.
The [aHash, BM25, tokenizer, age-core and derive audit](DEPENDENCY-AUDIT-2026-12-03-HASH-TOKEN-SEARCH-AGE-DERIVE.md)
records the selected patch paths, original archive checksums and Windows
verification for those findings.

The mirror contains dependency source and build inputs, not a vendored Rust
toolchain, native SDK, or separate release build artifacts.

If the lockfile changes, refresh the local directory source from the updated
lock before compiling. Use Cargo's directory-source format with
`--locked --versioned-dirs` and keep the generated source replacement settings
in `cargo-vendor.local.toml`. Do not edit checksummed mirror files in place:
make a local path patch for a dependency that KD4 needs to modify.

The [age, rendering, and allocation audit](DEPENDENCY-AUDIT-2026-12-03-AGE-RENDER-ALLOC.md)
records the archive checksums, local patch owners, and Windows verification
for its six dependencies.

The audited dependency fixes are maintained in the `arc-swap`, `async-trait`,
`axum`, and `h2` path patches under [`third_party`](../../third_party/).
The path patches apply with or without the checkout-local mirror. See the
[async-trait, ArcSwap, h2/HPACK, and Axum audit dispositions](ASYNC-HTTP-DEPENDENCY-AUDIT-2026-12-03.md).

## Native AVIF parser

The optional `avif-native` feature of the vendored image crate resolves
[the local mp4parse 0.17.0 source](../../third_party/mp4parse/SOURCE.md)
directly. This preserves item-selection information needed by the decoder.
The Codex image utility's default dependency features do not enable native
AVIF; the workspace lockfile is unchanged.

## HTTP CONNECT integration

The [aws-smithy-http-client 1.5.2](../../third_party/aws-smithy-http-client/)
path patch keeps the CONNECT transport's read-ahead wrapper through the
Rustls handshake and forwards connection metadata from that transport.
The version and features are unchanged. Original crates.io archive SHA-256:
`859a81364f8185349c584fb41cd8765a400cf982f447adada590cf008a9f3b85`.

## SQLx, WebSocket, and tracing audit

See the [audit reconciliation](DEPENDENCY-AUDIT-2026-12-03-SQLX-WEBSOCKET-TRACING.md)
for finding disposition and Windows verification. The
[zlib-rs 0.6.8](../../third_party/zlib-rs/) path patch lets the patched flate2
decoder expose a stored-block sync point to WebSocket permessage-deflate.

Original zlib-rs archive SHA-256:
`b268e58e7c693d7c271f93ffc4ba3b380412554231c85bf61ca7af91042a4112`.

## Tracing dispatch ownership

KD4 patches [tracing-core 0.1.36](../../third_party/tracing-core/) so that
`Box<Subscriber>` and `Arc<Subscriber>` forward dispatcher registration.
The [Registry](../../third_party/tracing-subscriber/src/registry/sharded.rs)
uses that registration to close parent spans through their owning dispatcher,
including when the last span handle is dropped on a different thread.

Original crates.io tracing-core archive SHA-256:
`db97caf9d906fbde555dd62fa95ddba9eecfd14cb388e4f491a66d74cd5fb79a`.

The [sharded-slab 0.1.7](../../third_party/sharded-slab/) path patch
lets Registry hide a slot during a same-fiber close drain and recycle it
only after its extensions are cleared. Held lookups still leave clearing
with the last reader. Original sharded-slab archive SHA-256:
`f40ca3c46823713e0d4209592e8d6e826aa57e928f09752619fc696c499637f6`.

## Search, allocation profiling, and terminal path patches

See the [five-report disposition](DEPENDENCY-AUDIT-2026-12-03-SEARCH-ALLOC-TERMINAL.md)
for the search, allocation accounting, and terminal findings and verification.

KD4 uses local patches for [aho-corasick 1.1.5](../../third_party/aho-corasick/),
[allocative 0.3.6](../../third_party/allocative/),
[anstyle-query 1.1.5](../../third_party/anstyle-query/), and
[anstyle-wincon 3.0.11](../../third_party/anstyle-wincon/). Cargo selects
the same patches with or without the checkout-local mirror. Original
crates.io archive SHA-256 hashes:

| Crate | Original SHA-256 |
| --- | --- |
| aho-corasick | `c982642fa9e8606056828ee9a8505737230110bb1099153c79efe865c59d12ba` |
| allocative | `d8cf9afc79c83d514444b55df3935d317da54b1ce3b17a133c646889cc260de8` |
| anstyle-query | `40c48f72fd53cd289104fc64099abca73db4166ad86ea0b4341abe65af83dadc` |
| anstyle-wincon | `291e6a250ff86cd4a820112fb8898808a366d8f9f58ce16d1f538353ad55747d` |

The Aho-Corasick unit test inventory includes `src/tests.rs` from upstream
commit `5178060ce73d91938f8582d0360e3be031380440`, which is recorded in the
crate archive. The FST adapter is compiled for tests only.

## Cryptography path patches

See the [audit dispositions and Windows verification](CRYPTO-AUDIT-2026-12-03.md).

The workspace uses [AEAD 0.5.2](../../third_party/aead-0.5.2/),
[AEAD 0.6.1](../../third_party/aead-0.6.1/), and
[AES 0.9.4](../../third_party/aes-0.9.4/) at the same versions as their
registry predecessors. Both AEAD versions are needed by different consumers.
The path sources were imported from these crates.io archives before applying
KD4 changes:

| Archive | Original SHA-256 |
| --- | --- |
| `aead-0.5.2.crate` | `d122413f284cf2d62fb1b7db97e02edb8cda96d769b16e443a4f6195e35662b0` |
| `aead-0.6.1.crate` | `1973cfbc1a2daf9cf550e74e1f088c28e7f7d8c1e1418fb6c9dc5184b7e84c99` |
| `aes-0.9.4.crate` | `fc0fc36d7440d015b45468ba08a21e80e056ebbd014c611c6298bb7503e04bd1` |

The [age](../../third_party/age/) integration suites exercise optional APIs.
To run both suites on Windows from that directory without changing the
library's defaults:

```powershell
cargo test --locked --release --test test_vectors --test testkit --features armor,async,legacy-decrypt,ssh,cli-common
```

## ArrayVec, error handling, allocation, and terminal stream path patches

The workspace selects these same-version sources with or without the
checkout-local mirror. The archives were checked against the previous lockfile;
the source and build inputs also matched the mirror before modification.

| Path patch | Original crates.io archive SHA-256 |
| --- | --- |
| [allocator-api2 0.2.21](../../third_party/allocator-api2/) | `683d7910e743518b0e34f1186f92494becacb047c7b6bf616c96772180fef923` |
| [anstream 1.0.0](../../third_party/anstream/) | `824a212faf96e9acacdbd09febd34438f8f711fb84e09a8916013cd7815ca28d` |
| [anyhow 1.0.105](../../third_party/anyhow/) | `2cb931c189b85683d69a5cfad41d4d418671e1ac413dd209f3f2fc31e3cfd902` |
| [arrayvec 0.7.8](../../third_party/arrayvec/) | `d3fb67a6e08acf24fdeccbac2cb6ac4305825bd1f117462e0e6f2f193345ad56` |

The [audit disposition](DEPENDENCY-AUDIT-2026-12-03.md) covers these crates
and the [allocative](../../third_party/allocative/) patch above.

## HTTP extraction and numeric/build-probe path patches

The locked Windows workspace uses these local sources automatically, with or
without the checkout-local registry mirror:

| Path patch | Original crates.io archive SHA-256 |
| --- | --- |
| [atoi 2.0.0](../../third_party/atoi/) | `f28d99ec8bfea296261ca1af174f24225171fea9664ba9003cbebee704810528` |
| [autocfg 1.5.1](../../third_party/autocfg/) | `f2032f911046de80f0a198e0901378627c33f59ea0ac00e363d481118bd70a53` |
| [atomic 0.5.3](../../third_party/atomic/) | `c59bdb34bc650a32731b31bd8f0829cc15d24a708ee31559e0bb34f2bc320cba` |
| [lock_free_hashtable 0.1.4](../../third_party/lock_free_hashtable/) | `ebf3631712f5b790675292ff827af269f5d9f920c920b77dc41d0485e3719612` |
| [axum-core 0.5.6](../../third_party/axum-core/) | `08c78f31d7b1291f7ee735c1c6780ccde7785daae9a9206026862dab7d8792d1` |

The atomic path patch and the hashtable bound are a pair. The Axum Form/JSON
failure handling uses the serialization-failure marker in the local Axum Core
patch.
