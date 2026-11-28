# Install Scripts

Repository instructions live in the root [AGENTS.md](../../AGENTS.md). This README is a
human-facing overview of the installer surface.

## Overview

This directory owns the Windows standalone Codex installer (`install.ps1`),
local build/activation publisher (`publish-local-codex.ps1`), staged PGO
wrapper (`publish-local-codex-pgo.ps1`), and Desktop context patch preparation
helper. Release installation downloads packages; local publishing builds from
this checkout. Neither is part of ordinary documentation maintenance, and
publishing or republishing requires explicit permission.

The installer fetches KD4 release artifacts from `ikhdark/KD4`, verifies release
digests, stages standalone package layouts under the Codex home directory,
exposes the selected binary on PATH, and handles conflicts with existing npm,
bun, or older standalone installs. Set `CODEX_RELEASE_REPOSITORY=owner/name` to
use another explicitly selected fork release source.

Uninstall retains the standalone root and its `install.lock` so a concurrent
installer cannot acquire a different lock or lose its newly installed files.

The standalone package layout is supported from Codex `0.133.0` onward. The
installer rejects older releases before requesting release assets; the retired
platform npm archive layout is not probed or installed.

## Build profiles

The configured Cargo profiles and publisher `-Profile` values are `dev`,
`rebuild`, `release` (final), and `pgo`. The publisher defaults to `release`.

## Regular local rebuilds

Use `just publish-local-codex-rebuild` for regular local rebuilds and publishing.
It uses the `rebuild` profile, inheriting every `release` setting except
`lto = "off"` and `codegen-units = 16`, with a separate
`codex-rs/target/publish-rebuild` build directory. It retains the final recipe's
frontend publishing, Desktop routing/restart options, freshness checks, and
rollback safeguards. The existing final and PGO commands are unchanged.

## Final builds

`release` uses optimization level 3, no debug info (`debug = 0`), Thin LTO,
one codegen unit for workspace crates and runtime dependencies, and incremental
compilation disabled. Build scripts, proc macros, and build-only dependencies
retain Cargo's build defaults. `pgo` inherits these settings.
Windows builds retain native CPU tuning,
the 8 MiB stack, and static CRT from the shared Cargo configuration.

The local publisher explicitly enables `/OPT:REF` (unused-code removal) and
`/OPT:ICF` (identical COMDAT folding) for Windows MSVC `rebuild` and `release`
builds and both PGO passes. These flags join the shared target flags; dev
publishes are unchanged. Direct Cargo builds do not use this publisher overlay.

`just publish-local-codex-final` (or `-Profile release`) is the normal local
publish command. It uses the `release` profile and `codex-rs/target/publish-release`
build directory; `cargo build --release` uses the same optimization settings but
does not install or restart Desktop.

## Local publishing

The publisher builds the CLI and Code Mode host,
including freshness checks, rollback, Desktop configuration, and restart
safety. When routing Desktop to KD4, the publisher defaults to the fork home
(`%USERPROFILE%\Desktop\LOCAL-KD`), not the upstream home. Override it with
`-LocalCodexHome` or `CODEX_LOCAL_CODEX_HOME`. Publishing can restart Desktop;
`-BuildOnly` only prepares the bundle. Existing protections may defer activation
when invoked inside Codex.
`just publish-local-codex-final` also passes `-PublishForkFrontend`: it publishes
the editable sibling `Codex-Fork` frontend and resolves Desktop restart to that
fork's executable, never the Store app. Override its location with `-ForkRoot`.
Its doctor subprocess receives the selected executable through process-only
`CODEX_DOCTOR_DESKTOP_PATH`; live stdio-peer and process-creation verification
remain required. Without that explicit selection, doctor retains Store discovery.
Unchanged reconciled frontend source is a no-op. Changes are syntax-compiled and
built from the complete canonical working source into a fresh rollback-safe stage
using the fork's `patches/deployment.py`, then installed with its existing source,
changelog, baseline-pair, running-app, integrity and rollback safeguards.
Close the fork safely first; `-Force` does not bypass the frontend installer guard.
`-DryRun` inspects without staging/installing; `-BuildOnly` remains backend-only.
Direct publisher calls without `-PublishForkFrontend` retain backend-only/Store
behavior. Frontend installation precedes backend activation, using separate
transactions: a later backend failure leaves the verified frontend installed and
its matched rollback bundle available. No profile or user-data migration occurs.

Ordinary publishes reuse a current content-bound build by default. `-BuildOnly`
bypasses publisher-level build reuse and invokes Cargo unless `-DryRun` was
selected; Cargo can still reuse fresh compilation units. Build freshness includes
the bytes of the automatically selected Cargo Rusty V8 cache archive, not just
explicit overrides. A cached archive change invalidates reuse even if timestamps
are preserved.

External `-SkipBuild -SourceBundleManifest` bundles use their verified target,
version, inventory identity, and file digests rather than scanning the unrelated
local Cargo checkout. Locally built bundles still require content-bound stamps.

A local Cargo build also writes `build-receipt.json` beside the CLI and Code Mode
host. It records the actual Cargo invocation, compiler/toolchain probes, selected
compile environment and linker identities, Cargo-reported executable profile
settings, configuration digests and the publisher's exact temporary overlay,
and the publisher source-file inventory. The receipt names both executables
by size and SHA-256; the freshness stamp separately binds its digest so
auto-skip can reuse the original evidence, not recreate it from the new shell.
An authenticated receipt travels with both executables when the runtime bundle
is replaced. A legacy stamp without a receipt does not authenticate any adjacent
sidecar. An already-current installed executable pair is not replaced and its
receipt is not refreshed. Frontend installation, Desktop routing and a requested
restart are separate from backend replacement. The receipt is not a trace of every compiler/linker subprocess, a reusable managed frozen
bundle, or a record of dynamically selected session instructions.

The local publisher does not download a missing Rusty V8 archive by default.
Reuse its Cargo cache, pass `-RustyV8Archive` or `RUSTY_V8_ARCHIVE` with an
existing local archive, or opt into `-AllowRustyV8Download` only when downloading
is authorized. A missing archive is not permission to provision the machine.

KD4 always runs with full filesystem and network access, including legacy
restricted-mode config and CLI inputs. Approval policy remains independent.
The legacy `codex sandbox` command runs its child directly; `codex sandbox setup`
is unsupported and performs no provisioning or configuration changes. Current
packages and local/PGO bundles do not build, require, or install sandbox helpers.
Existing installed helper files and historical rollback evidence are left intact.

Before activation, close processes using either installed bundle executable
or retained legacy sandbox helpers; before restart, close Desktop as well. The
publisher cannot prove
home ownership or live chat state from an executable path, so it refuses to stop
even apparently idle processes without `-Force`. That switch explicitly permits
interruption across **all homes** sharing those executables. Historical unfinished
rollouts do not block publishing. `-AllowRunningTarget` still skips bundle-process
shutdown; it does not authorize stopping Desktop or bypass Windows file locks.

Recovery retains the journal and reports an error if an unverified activation
needs a previous installation whose rollback directory is missing. Do not delete
that journal to bypass recovery: restore the previous bundle through manual
recovery first. Mutex ownership is released even when recovery fails.

## Profile-guided optimization (PGO)

`publish-local-codex-pgo.ps1` orchestrates four explicit stages. Running
`just publish-local-codex-pgo` defaults to **Prepare**, not installation. It uses
the existing publisher for Cargo builds, build stamps, transactional installation,
fork-home routing, rollback, and live-chat/restart protection. The final recipe
remains available unchanged. No speedup is assumed or promised.

When toolchain setup is authorized, install the matching profiler tools once
from `codex-rs` (not a random system LLVM); otherwise reuse an existing component:

```powershell
rustup component add llvm-tools-preview
```

Then run from the checkout root:

```powershell
just publish-local-codex-pgo -Stage Prepare
just publish-local-codex-pgo -Stage Train -TrainingScript C:\workloads\train-kd4.ps1
just publish-local-codex-pgo -Stage Optimize
# Outside Codex, after other chats finish:
just publish-local-codex-pgo -Stage Publish
```

Prepare builds an instrumented `pgo` bundle and copies the CLI and Code Mode host
into a private training bundle. It cannot install that bundle.
Train runs **your selected PowerShell script**, which must perform representative
workloads, check their outcomes, fail with a nonzero exit code on failure, and wait
for all child processes to exit normally. It receives these process-only variables:

- `CODEX_CLI_PATH`: the instrumented CLI; invoke this, not `codex` from PATH.
- `CODEX_CODE_MODE_HOST_PATH`: its matching instrumented Code Mode host.
- `CODEX_HOME`/`CODEX_SQLITE_HOME`: the selected fork home and its SQLite directory.
- `LLVM_PROFILE_FILE`: a fresh, per-training-run `.profraw` output pattern.

For example, your training script could contain the following, with your own
representative prompts and independent outcome checks:

```powershell
Set-Location C:\workloads\disposable-repository
& $env:CODEX_CLI_PATH exec 'Inspect the parser and explain how malformed input is handled.'
if ($LASTEXITCODE -ne 0) { throw 'Training task failed' }
# Add representative read/edit/tool/Code Mode tasks; verify their actual outcomes.
```

Training can invoke the model, consume tokens, and modify its selected workload
workspace. Use disposable workspaces; do not edit this checkout during training.
The wrapper does not launch Desktop, copy credentials, or invent a training corpus.
`doctor`/`--version` alone are not representative training. Normal fork-home
credentials/configuration remain in use unless you select `-LocalCodexHome`.

Optimize merges only the last successful training run with the pinned toolchain's
`llvm-profdata`, then builds optimized `pgo` binaries without installing them. Both passes
use the same `pgo` Cargo profile (inheriting `release` settings), with
incremental compilation disabled and separate, explicitly targeted Cargo output
directories and build stamps. `publish-pgo-instrumented` is an output directory,
not another profile. `-PgoGenerateDirectory` selects instrumentation;
`-PgoProfileData` selects optimization, and the publisher requires exactly one.
Using the same Cargo profile preserves crate identities across the
instrumentation/use passes. Windows stack,
static CRT, and native-CPU flags are preserved; sccache is bypassed. Ambient global
Rust flags and Cargo profile/incremental overrides are rejected.

Source/toolchain/settings drift, changed training bundles/profiles, failed or
still-running training, and mismatched optimized artifacts block the next stage.
Changed source requires Prepare and Train again. Merged profiles use SHA-256-named
files. Publish revalidates the selected profile and optimized bundle without
rebuilding. No stages run concurrently in the same `-WorkDir`.

State, raw profiles, and immutable training bundles are retained under
`codex-rs/target/pgo` by default. Use the same optional `-WorkDir` for every stage;
it may be elsewhere outside the checkout or beneath `codex-rs/target`. Old runs are
not recursively deleted. Keep the same `-RustyV8Archive`/environment settings across
stages if you override them. Publish accepts `-InstallDir`, `-LocalCodexHome`, and
the existing explicit `-Force` interruption override; normally close runtime and
Desktop processes first, rather than merely waiting for idle chats.
Activation may still be deferred when called inside Codex.

Compare the optimized bundle against a same-source normal final build on separate,
held-out tasks before publishing. Use KDR for real session comparisons. PGO targets
local Rust CPU work, not model/network latency.
