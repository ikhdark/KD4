# Shared Windows builds

This directory in KD4 owns the build entrypoints and Cargo configuration used
by KD4, KDR, KDA, and KDvUP. Keep the checkouts beside each other.

| Consumer | Entrypoint | Implementation here |
|---|---|---|
| KD4 | `just cargo-lane LANE cargo …` | `rust_build_status.py` |
| KD4 packaging | `scripts/codex_package/build_codex_package.py` | `package_cargo.py` for local compilation |
| KDR | `.\kdr.cmd managed-cargo …` | `kdr_legacy/` (managed lanes and frozen build receipts) |
| KDA | `.\scripts\build-cargo.ps1 -- build …` | `kda-cargo.ps1`, sharing KD4's Cargo admission |
| KDvUP | `.\scripts\kdvup\kdvup.cmd ab build …` from KDR | The same managed Cargo lane and frozen-receipt code as KDR |

`cargo-config.toml` supplies the common target rustflags and dev profile.
`build-resources.toml` supplies resource pool defaults. Package manifests,
lockfiles, and repository-specific Cargo settings stay with their projects.
Rustup discovers the toolchain from each build directory, so its toolchain
files stay at their existing locations.
