set working-directory := "codex-rs"
set positional-arguments
export KD4_JUST_ROOT := justfile_directory()
export JUST_SHELL := justfile_directory() / "scripts/build/just-shell.py"
set shell := ["python", "-c", 'import os, runpy; runpy.run_path(os.environ["JUST_SHELL"], run_name="__main__")']
set windows-shell := ["python", "-c", 'import os, runpy; runpy.run_path(os.environ["JUST_SHELL"], run_name="__main__")']

python := "python"
# Warm wait for sealed snapshots or explicit cold overflow, not an admission timeout.
# In-place and shared-checkout mirrors default to 60s; --no-cold-overflow waits for reuse.
rust_validation_wait_seconds := "0"

# Display help without starting PowerShell.
[script("python")]
help:
    import subprocess
    import sys
    sys.exit(subprocess.run(["just", "-l"], check=False).returncode)

# `codex`
alias c := codex
codex *args:
    $target_args = @(); if ($env:CODEX_CARGO_LANE_TARGET_DIR) { $target_args = @("--target-dir", $env:CODEX_CARGO_LANE_TARGET_DIR); Remove-Item Env:CODEX_CARGO_LANE_TARGET_DIR }; if (!$env:CODEX_CODE_MODE_HOST_PATH) { cargo build @target_args --bin codex-code-mode-host; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE } }; cargo run @target_args --bin codex -- {args}; exit $LASTEXITCODE

# Prefer the already-built debug pair (may be stale); otherwise build both.
[windows]
alias codex-fast := codex-stale-ok

[windows]
codex-lane *args:
    just cargo-lane codex just codex {args}; exit $LASTEXITCODE

[windows]
codex-stale-ok *args:
    $forwarded_args = @($args | Select-Object -Skip 1); $bin = "target\debug\codex.exe"; if ((Test-Path -LiteralPath $bin -PathType Leaf) -and ($env:CODEX_CODE_MODE_HOST_PATH -or (Test-Path -LiteralPath "target\debug\codex-code-mode-host.exe" -PathType Leaf))) { & $bin @forwarded_args; exit $LASTEXITCODE }; just codex @forwarded_args; exit $LASTEXITCODE

# `codex exec`
exec *args:
    just codex exec {args}; exit $LASTEXITCODE

# Run the CLI version of the file-search crate.
file-search *args:
    cargo run --bin codex-file-search -- {args}

# Build the CLI and run the app-server test client in one target lane.
[windows]
app-server-test-client *args:
    $forwarded_args = @($args | Select-Object -Skip 1); python (Join-Path $env:KD4_JUST_ROOT "scripts\build\rust_build_status.py") run-lane --lane app-server-test-client --warm-wait-seconds "{{ rust_validation_wait_seconds }}" -- just _app-server-test-client-reserved @forwarded_args; exit $LASTEXITCODE

[windows]
_app-server-test-client-reserved *args:
    $forwarded_args = @($args | Select-Object -Skip 1); $target_dir = $env:CODEX_CARGO_LANE_TARGET_DIR; Remove-Item Env:CODEX_CARGO_LANE_TARGET_DIR -ErrorAction SilentlyContinue; if ([string]::IsNullOrWhiteSpace($target_dir)) { throw "missing Cargo lane reservation" }; cargo build --target-dir $target_dir -p codex-cli -p codex-code-mode-host; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }; cargo run --target-dir $target_dir -p codex-app-server-test-client -- --codex-bin (Join-Path $target_dir "debug\codex.exe") @forwarded_args

# Format the justfile and Rust code; --rust-package scopes Rust to one package.
[script("python")]
fmt *args:
    import os
    import runpy
    import sys
    from pathlib import Path

    script = str(Path(os.environ["KD4_JUST_ROOT"]) / "scripts/maintenance/format.py")
    sys.argv = [script, "--fast-local", *sys.argv[1:]]
    runpy.run_path(script, run_name="__main__")

# Check the high-frequency local formatter set without modifying files.
[script("python")]
fmt-check-fast *args:
    import os
    import runpy
    import sys
    from pathlib import Path

    script = str(Path(os.environ["KD4_JUST_ROOT"]) / "scripts/maintenance/format.py")
    sys.argv = [script, "--check", "--fast-local", *sys.argv[1:]]
    runpy.run_path(script, run_name="__main__")

# Format the justfile, Rust, Prettier targets, Python SDK code, and Python scripts.
[script("python")]
fmt-full *args:
    import os
    import runpy
    import sys
    from pathlib import Path

    script = str(Path(os.environ["KD4_JUST_ROOT"]) / "scripts/maintenance/format.py")
    sys.argv = [script, *sys.argv[1:]]
    runpy.run_path(script, run_name="__main__")

# Check formatting without modifying files.
[script("python")]
fmt-check *args:
    import os
    import runpy
    import sys
    from pathlib import Path

    script = str(Path(os.environ["KD4_JUST_ROOT"]) / "scripts/maintenance/format.py")
    sys.argv = [script, "--check", *sys.argv[1:]]
    runpy.run_path(script, run_name="__main__")
[windows]
fix *args:
    $forwarded_args = @($args | Select-Object -Skip 1); python (Join-Path $env:KD4_JUST_ROOT "scripts\build\rust_build_status.py") run-lane --lane auto --warm-wait-seconds "{{ rust_validation_wait_seconds }}" -- cargo clippy --keep-going --fix --allow-dirty @forwarded_args; exit $LASTEXITCODE

[windows]
alias fix-workspace := fix

# Keep checking independent crates after an error, without hiding diagnostics.
[windows]
clippy *args:
    $forwarded_args = @($args | Select-Object -Skip 1); python (Join-Path $env:KD4_JUST_ROOT "scripts\build\rust_build_status.py") run-lane --lane auto --warm-wait-seconds "{{ rust_validation_wait_seconds }}" -- cargo clippy --keep-going @forwarded_args; exit $LASTEXITCODE
[windows]
cargo-shear *args:
    @$forwarded_args = @($args | Select-Object -Skip 1); if ($forwarded_args.Count -gt 0 -and $forwarded_args[0] -eq "--") { $forwarded_args = @($forwarded_args | Select-Object -Skip 1) }; cargo shear --version *> $null; if ($LASTEXITCODE -ne 0) { Write-Error "cargo-shear is not installed. Install with: cargo install cargo-shear"; exit 2 }; cargo shear --deny-warnings @forwarded_args

# Run both lint passes even if Clippy fails, then summarize their exit codes.
# Extra arguments select the Clippy scope; cargo-shear scans the workspace.
[windows]
[script("python")]
lint-rust *clippy_args:
    import subprocess
    import sys
    clippy_code = subprocess.run(
        ["just", "--set", "rust_validation_wait_seconds", "{{ rust_validation_wait_seconds }}", "clippy", *sys.argv[1:]],
        check=False,
    ).returncode
    shear_code = subprocess.run(["just", "cargo-shear"], check=False).returncode
    print(f"\nRust lint summary: Clippy exit {clippy_code}; cargo-shear exit {shear_code}.", flush=True)
    sys.exit(clippy_code or shear_code)

[windows]
[script("python")]
install:
    import os
    import shutil
    import subprocess
    import sys
    from pathlib import Path

    def run(args, *, capture=False):
        result = subprocess.run(args, check=False, text=True, stdout=subprocess.PIPE if capture else None)
        if result.returncode:
            sys.exit(result.returncode)
        return result.stdout.strip() if capture else None

    def version_error(message):
        print(message, file=sys.stderr)
        sys.exit(2)

    required = (7, 5)
    pwsh = shutil.which("pwsh.exe")
    if pwsh is None:
        version_error("PowerShell 7.5 or newer is required. Install it before running setup.")
    actual = run([pwsh, "-NoProfile", "-Command", "$PSVersionTable.PSVersion.ToString()"], capture=True)
    if tuple(map(int, actual.split(".")[:2])) < required:
        version_error(f"PowerShell 7.5 or newer is required; found {actual}.")

    run(["rustup", "show", "active-toolchain"])
    versions = Path(os.environ["KD4_JUST_ROOT"]) / "scripts/common/tool_versions.py"
    rustfmt_toolchain = run([sys.executable, str(versions)], capture=True)
    run(["rustup", "toolchain", "install", rustfmt_toolchain, "--profile", "minimal", "--component", "rustfmt"])
    run(["cargo", "fetch"])

[no-cd]
[windows]
publish-local-codex-final *args:
    @powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $env:KD4_JUST_ROOT "scripts\install\publish-local-codex.ps1") -Concise -Profile release -CloseRunningTargetTimeoutSeconds 30 -ConfigureDesktopLocalCli -DesktopCliEnvironmentTarget User -PublishForkFrontend -RestartDesktopIfNeeded {args}

# Regular local rebuild/publish with release settings, no LTO and 16 codegen units.
[no-cd]
[windows]
publish-local-codex-rebuild *args:
    @powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $env:KD4_JUST_ROOT "scripts\install\publish-local-codex.ps1") -Concise -Profile rebuild -CloseRunningTargetTimeoutSeconds 30 -ConfigureDesktopLocalCli -DesktopCliEnvironmentTarget User -PublishForkFrontend -RestartDesktopIfNeeded {args}

[no-cd]
[windows]
publish-local-codex-pgo *args:
    @powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $env:KD4_JUST_ROOT "scripts\install\publish-local-codex-pgo.ps1") {args}

[no-cd]
[windows]
prepare-codex-release version:
    @{{ python }} (Join-Path $env:KD4_JUST_ROOT "scripts\codex_package\build_codex_package.py") --target x86_64-pc-windows-msvc --cargo-profile release --release-version $args[1] --package-dir (Join-Path $env:KD4_JUST_ROOT "_build\packages\$($args[1])-x64") --release-dir (Join-Path $env:KD4_JUST_ROOT "_build\release\$($args[1])") --force; exit $LASTEXITCODE
    @{{ python }} (Join-Path $env:KD4_JUST_ROOT "scripts\codex_package\build_codex_package.py") --target aarch64-pc-windows-msvc --cargo-profile release --release-version $args[1] --package-dir (Join-Path $env:KD4_JUST_ROOT "_build\packages\$($args[1])-arm64") --release-dir (Join-Path $env:KD4_JUST_ROOT "_build\release\$($args[1])") --force; exit $LASTEXITCODE

[windows]
_sign-codex-release-preflight:
    if (-not (Get-Command cosign -ErrorAction SilentlyContinue)) { throw "cosign is required" }

[windows]
_publish-codex-release-preflight:
    if ([string]::IsNullOrWhiteSpace($env:CODEX_RELEASE_CERTIFICATE_IDENTITY) -or [string]::IsNullOrWhiteSpace($env:CODEX_RELEASE_OIDC_ISSUER)) { throw "Set CODEX_RELEASE_CERTIFICATE_IDENTITY and CODEX_RELEASE_OIDC_ISSUER to the authorized Sigstore identity" }; if (-not (Get-Command gh -ErrorAction SilentlyContinue)) { throw "gh is required" }

# Dot-prefixed files in a release dir are packager state (publication locks), not assets.
[no-cd]
[windows]
sign-codex-release version: _sign-codex-release-preflight (prepare-codex-release version)
    $releaseDir = (Join-Path $env:KD4_JUST_ROOT "_build\release\$($args[1])"); $unsignedAssets = @(Get-ChildItem -LiteralPath $releaseDir -File | Where-Object { $_.Name -notlike '*.sigstore.json' -and $_.Name -notlike '.*' }); if (!$unsignedAssets.Count) { throw 'No prepared release assets to sign' }; foreach ($asset in $unsignedAssets) { cosign sign-blob --yes --bundle "$($asset.FullName).sigstore.json" $asset.FullName; if ($LASTEXITCODE -ne 0) { throw "cosign failed for $($asset.Name)" } }

[no-cd]
[windows]
publish-codex-release version: _publish-codex-release-preflight (sign-codex-release version)
    $releaseDir = (Join-Path $env:KD4_JUST_ROOT "_build\release\$($args[1])"); $tag = "rust-v$($args[1])"; $unsignedAssets = @(Get-ChildItem -LiteralPath $releaseDir -File | Where-Object { $_.Name -notlike '*.sigstore.json' -and $_.Name -notlike '.*' }); if (!$unsignedAssets.Count) { throw 'No prepared release assets to publish' }; $assets = @(foreach ($asset in $unsignedAssets) { $bundle = "$($asset.FullName).sigstore.json"; cosign verify-blob --bundle $bundle --certificate-identity $env:CODEX_RELEASE_CERTIFICATE_IDENTITY --certificate-oidc-issuer $env:CODEX_RELEASE_OIDC_ISSUER $asset.FullName | Out-Host; if ($LASTEXITCODE -ne 0) { throw "Sigstore verification failed for $($asset.Name)" }; $asset.FullName; $bundle }); gh release create $tag @assets --repo ikhdark/KD4 --verify-tag --title $tag; if ($LASTEXITCODE -ne 0) { throw "gh release create failed" }; $expected = @($assets | ForEach-Object { Split-Path -Leaf $_ } | Sort-Object); $actual = @(gh release view $tag --repo ikhdark/KD4 --json assets --jq '.assets[].name'); if ($LASTEXITCODE -ne 0) { throw "gh release view failed; published release inventory is unverified" }; if (Compare-Object $expected $actual -CaseSensitive) { throw "Published release inventory does not match the prepared assets" }

[no-cd]
[windows]
sccache-stats:
    @powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $env:KD4_JUST_ROOT "scripts\build\sccache-perf.ps1") stats

[no-cd]
[windows]
sccache-reset:
    @powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $env:KD4_JUST_ROOT "scripts\build\sccache-perf.ps1") reset

[no-cd]
[windows]
sccache-restart:
    @powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $env:KD4_JUST_ROOT "scripts\build\sccache-perf.ps1") restart

[windows]
rust-perf-env *args:
    $forwarded_args = @($args | Select-Object -Skip 1); & (Join-Path $env:KD4_JUST_ROOT "scripts\build\invoke-rust-perf-env.ps1") -CargoTargetLane "perf" -WorkingDirectory (Join-Path $env:KD4_JUST_ROOT "codex-rs") -ProgramArgs $forwarded_args; exit $LASTEXITCODE

cargo-fetch:
    cargo fetch

release package:
    python (Join-Path $env:KD4_JUST_ROOT "scripts/common/process_owner.py") -- cargo build --profile release -p $args[1]; exit $LASTEXITCODE

# Use "--" instead of a lane name to select it from the Cargo command.
[windows]
cargo-lane lane *args:
    @$lane = $args[1]; if ($lane -eq "--") { $lane = "auto" }; python (Join-Path $env:KD4_JUST_ROOT "scripts\build\rust_build_status.py") run-lane --lane $lane --warm-wait-seconds "{{ rust_validation_wait_seconds }}" -- @($args | Select-Object -Skip 2); exit $LASTEXITCODE

# Print the existing frozen build receipt for an exact Cargo command; never build.
[windows]
cargo-artifacts *args:
    @python (Join-Path $env:KD4_JUST_ROOT "scripts\build\rust_build_status.py") find-bundle --repo-root $env:KD4_JUST_ROOT --receipt -- @($args | Select-Object -Skip 1); exit $LASTEXITCODE

[no-cd]
target-disk:
    @{python-recipe}{{ python }}

[no-cd]
target-prune *args:
    @{python-recipe}{{ python }}

# Preview target cache cleanup with `just target-optimize-dry-run` before pruning.
[no-cd]
target-optimize *args:
    @{python-recipe}{{ python }}

[no-cd]
target-optimize-dry-run *args:
    @{python-recipe}{{ python }}

[no-cd]
lanes:
    @{python-recipe}{{ python }}

[windows]
check-lane package *args:
    @$forwarded_args = @($args | Select-Object -Skip 2); python (Join-Path $env:KD4_JUST_ROOT "scripts\build\rust_build_status.py") run-lane --lane $args[1] --warm-wait-seconds "{{ rust_validation_wait_seconds }}" -- cargo check -p $args[1] @forwarded_args; exit $LASTEXITCODE

[windows]
clippy-lane package *args:
    @python (Join-Path $env:KD4_JUST_ROOT "scripts\build\rust_build_status.py") run-lane --lane $args[1] --warm-wait-seconds "{{ rust_validation_wait_seconds }}" -- cargo clippy --keep-going -p $args[1] @($args | Select-Object -Skip 2); exit $LASTEXITCODE

[windows]
watch-lane package *args:
    @python (Join-Path $env:KD4_JUST_ROOT "scripts\build\rust_build_status.py") run-lane --lane $args[1] --warm-wait-seconds "{{ rust_validation_wait_seconds }}" -- just _watch-lane-reserved $args[1] @($args | Select-Object -Skip 2); exit $LASTEXITCODE

[windows]
_watch-lane-reserved package *args:
    $forwarded_args = @($args | Select-Object -Skip 2); $target_dir = $env:CODEX_CARGO_LANE_TARGET_DIR; Remove-Item Env:CODEX_CARGO_LANE_TARGET_DIR -ErrorAction SilentlyContinue; if ([string]::IsNullOrWhiteSpace($target_dir)) { throw "missing Cargo lane reservation" }; $env:CARGO_TARGET_DIR = $target_dir; cargo watch -x "check -p $($args[1])" @forwarded_args; exit $LASTEXITCODE

# Fix only the named package in its own lane.
[windows]
fix-lane package *args:
    @python (Join-Path $env:KD4_JUST_ROOT "scripts\build\rust_build_status.py") run-lane --lane $args[1] --warm-wait-seconds "{{ rust_validation_wait_seconds }}" -- cargo clippy --keep-going --fix --allow-dirty -p $args[1] @($args | Select-Object -Skip 2); exit $LASTEXITCODE

[windows]
release-lane *args:
    @python (Join-Path $env:KD4_JUST_ROOT "scripts\build\rust_build_status.py") run-lane --lane release --warm-wait-seconds "{{ rust_validation_wait_seconds }}" -- cargo build --release @($args | Select-Object -Skip 1); exit $LASTEXITCODE

# Build the default Cargo workspace members with the release profile.
build-for-release *args:
    python (Join-Path $env:KD4_JUST_ROOT "scripts/common/process_owner.py") -- cargo build --release {args}; exit $LASTEXITCODE

# Show duplicate crate versions in the CLI build graph.
deps-duplicates *args:
    cargo tree -d -p codex-cli {args}

# Show duplicate crate versions across the Windows workspace build graph.
deps-duplicates-workspace *args:
    cargo tree -d --workspace {args}

[windows]
release-build-fast *args:
    # Standalone release compile proof only; publish-local-codex reads the profile target, not this lane artifact.
    $forwarded_args = @($args | Select-Object -Skip 1); $command_args = @("cargo", "build", "--release", "-p", "codex-cli") + $forwarded_args; & (Join-Path $env:KD4_JUST_ROOT "scripts\build\invoke-rust-perf-env.ps1") -CargoTargetLane "release-cli" -WorkingDirectory (Join-Path $env:KD4_JUST_ROOT "codex-rs") -ProgramArgs $command_args; exit $LASTEXITCODE

# Regenerate the thread-config protobuf bindings through the platform-native wrapper.
[no-cd]
[windows]
generate-config-proto *args:
    $forwarded_args = @($args | Select-Object -Skip 1); powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $env:KD4_JUST_ROOT "codex-rs\config\scripts\generate-proto.ps1") @forwarded_args; exit $LASTEXITCODE

# Verify the checked-in thread-config protobuf binding without replacing it.
[no-cd]
[windows]
generate-config-proto-check:
    @powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $env:KD4_JUST_ROOT "codex-rs\config\scripts\generate-proto.ps1") -Check

# Regenerate or verify the checked-in exec-server relay protobuf binding.
generate-exec-server-relay-proto:
    just cargo-lane auto cargo run --manifest-path (Join-Path $env:KD4_JUST_ROOT "codex-rs/Cargo.toml") -p codex-exec-server --example generate-relay-proto; exit $LASTEXITCODE

generate-exec-server-relay-proto-check:
    just cargo-lane auto cargo run --manifest-path (Join-Path $env:KD4_JUST_ROOT "codex-rs/Cargo.toml") -p codex-exec-server --example generate-relay-proto -- --check; exit $LASTEXITCODE

# Check both checked-in protobuf bindings using their existing freshness checks.
[windows]
protos-check: generate-config-proto-check generate-exec-server-relay-proto-check
# Typecheck the TypeScript SDK.
[windows]
sdk-ts-check:
    pnpm --dir $env:KD4_JUST_ROOT --filter @openai/codex-sdk run typecheck

# Lint the Python SDK.
[windows]
sdk-python-check:
    $env:UV_PROJECT_ENVIRONMENT = (Join-Path $env:KD4_JUST_ROOT ".cache/sdk-python-check"); uv sync --directory (Join-Path $env:KD4_JUST_ROOT "sdk/python") --group dev --no-install-package openai-codex-cli-bin; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }; uv run --directory (Join-Path $env:KD4_JUST_ROOT "sdk/python") --no-sync ruff check .; exit $LASTEXITCODE

# Check the codex-cli npm wrapper entrypoint for syntax errors.
[no-cd]
codex-cli-wrapper-check:
    node --check (Join-Path $env:KD4_JUST_ROOT "codex-cli/bin/codex.js")
# Regenerate the editor schema from ConfigToml.
[windows]
write-config-schema:
    @just cargo-lane auto cargo run -p codex-core --bin codex-write-config-schema -- --out (Join-Path $env:KD4_JUST_ROOT "codex-rs/core/config.schema.json"); exit $LASTEXITCODE

# Fail if the checked-in editor schema differs from ConfigToml; do not write.
[windows]
check-config-schema:
    @just cargo-lane auto cargo run -p codex-core --bin codex-write-config-schema -- --check --out (Join-Path $env:KD4_JUST_ROOT "codex-rs/core/config.schema.json"); exit $LASTEXITCODE

# Regenerate hook schema artifacts through the Rust workspace from any cwd.
write-hooks-schema:
    just cargo-lane auto cargo run --manifest-path (Join-Path $env:KD4_JUST_ROOT "codex-rs/Cargo.toml") -p codex-hooks --bin write_hooks_schema_fixtures; exit $LASTEXITCODE

# Run the argument-comment Dylint checks across codex-rs.
[no-cd]
[windows]
argument-comment-lint *args:
    $forwarded_args = {args}; {{ python }} (Join-Path $env:KD4_JUST_ROOT "tools/argument-comment-lint/run.py") @forwarded_args

# Tail logs from the state SQLite database
[windows]
log *args:
    $forwarded_args = {args}; if ($forwarded_args.Count -gt 0 -and $forwarded_args[0] -eq "--") { $forwarded_args = @($forwarded_args | Select-Object -Skip 1) }; cargo run -p codex-state --bin logs_client -- @forwarded_args
