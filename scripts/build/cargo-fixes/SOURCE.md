# KD4 Cargo upstream source

The build starts with the complete, authenticated upstream Cargo tree and
applies required KD4 correctness fixes in its fresh staging directory. The historical
partial import is not needed and is no longer kept in this checkout.

- Upstream: [rust-lang/cargo@3acc79c0c841844675bc53a605922dbfc441e750](https://github.com/rust-lang/cargo/commit/3acc79c0c841844675bc53a605922dbfc441e750), 2026-11-05. GitHub reports a valid signature and tree `eba02717e126bf430f01b503a9e6ec3ddd49b673`. The original Rustup stable Cargo reports the same commit and release `1.100.1`.
- Source: [GitHub source archive](https://codeload.github.com/rust-lang/cargo/tar.gz/3acc79c0c841844675bc53a605922dbfc441e750), SHA-256 `f2893d0562f9445fb2510f84ead290919f80b978e38432d91615b70f5033bf41`. The Windows build fetches the pinned archive automatically if no cached copy exists. It verifies the digest before extracting into a fresh staging directory and retains tests, fixtures, symlinks, templates, and the full upstream lockfile. Upstream tests are not run.
- Local fixes: [source overlays](./) are applied automatically after extraction. They change selected production Rust files and record an existing locked dependency for Cargo's cfg parser. Each source hash and exact preimage must match. The cached archive, upstream tests, fixtures, and templates are unchanged. See the [per-finding audit reconciliation](./AUDIT.md) for limits and verification.
- From the KD4 root, run `pwsh.exe -NoProfile -File scripts/build/build-vendored-cargo.ps1`. The entrypoint uses an already-installed matching Cargo and rustc for a locked, executable-only, all-static release build. It tries the numeric Rustup toolchain first and accepts installed stable only if the same identity checks pass; it does not install or update Rustup components. It supplies Cargo's documented `git-commit-info` sidecar in staging and uses the Rust release metadata expected by upstream. This is not a bit-for-bit reproduction of the Rustup binary.
- The build prints the source directory, verified archive digest, executable identity, and executable SHA-256. Build artifacts, cache, and staging are under `.scratch/`. The build itself does not edit PATH or Rustup.

The ordered list in [the overlay applicator](../apply-vendored-cargo-fixes.ps1)
is authoritative, not a directory glob. Guards refer to the original archive
bytes even when an exact edit depends on an earlier overlay. In particular,
`invalidation.json` preserves the observation events in `freshness.json`
while publishing the short fingerprint last. The additional production
module `src/util/kd4_observation.rs` is created only at a vacant path.
See the [Cargo observation contract](OBSERVATIONS.md) for the production
boundaries, wire fields, matching rules and unavailable populations.

The stock bootstrap is not the dispatcher. For isolated verification, use
the built executable as `cargo-real.exe` beside a locally compiled
`cargo_dispatch.rs` named `cargo.exe` and the single-line `rustup-path.txt`
locator. Invoke that dispatcher from the actual workspace. Running the
payload directly without the Rustup environment can select different
compilers in dependency and workspace directories. The payload version
alone does not identify which overlays are present.

The machine installation uses `C:\Program Files\KD4 Cargo` on Windows.
The KD4 local publisher uses the installed `cargo.exe` dispatcher by absolute
path, even if the caller's PATH still resolves to stock Cargo. If the dispatcher
is not installed, the publisher uses the first Cargo application on PATH.
The dispatcher uses the caller's Rustup for toolchain selection and starts the
adjacent source-built `cargo-real.exe`. For recovery, invoke the original
Rustup `cargo.exe` proxy by absolute path, or remove the KD4 Cargo directory
from machine PATH. A shell that already had PATH in memory may need to be
reopened.

The publisher's local skip key binds the selected Cargo launcher bytes and,
for the dispatcher, the adjacent payload and locator bytes. This is separate
from the version probe. A different overlay build can report the same pin.
Local input inventory also includes the staged bundled-skill tree; this does
not make it a frozen dependency closure or authorize automatic publication.

The runtime write policy independently checks the archive digest and the
complete file contents before admitting a single create-only native patch
that would otherwise be mistaken for test authorship. A vendor path alone
does not qualify. Test execution and modifications that introduce test code
remain subject to the existing restrictions.
