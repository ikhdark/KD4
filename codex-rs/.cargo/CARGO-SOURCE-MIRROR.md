# Checkout-local Cargo source mirror

This checkout can resolve the complete locked third-party graph from
[`third_party/cargo-vendor`](../../third_party/cargo-vendor/). Each external
package has a versioned directory and a Cargo checksum manifest. Cargo uses
the mirror automatically through `cargo-vendor.local.toml` when that file is
present; checkouts without the local file retain their normal registry and Git
configuration. Both the mirror and the generated configuration stay out of Git.

Existing path-based KD4 patches and forks still use their original paths.
Both pinned Rustix versions are path patches so Cargo can resolve its
full lockfile without `linux-raw-sys`. Their Windows source is unchanged.
The relay generator uses the Windows protoc package directly.
`Cargo.lock` continues to record the upstream revisions and archive checksums.
The mirror contains dependency source and build inputs, not a vendored Rust
toolchain, native SDK, or separate release build artifacts.

If the lockfile changes, refresh the local directory source from the updated
lock before compiling. Use Cargo's directory-source format with
`--locked --versioned-dirs` and keep the generated source replacement settings
in `cargo-vendor.local.toml`. Do not edit checksummed mirror files in place:
make a local path patch for a dependency that KD4 needs to modify.
