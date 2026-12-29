set working-directory := "codex-rs"
set positional-arguments
export KD4_JUST_ROOT := justfile_directory()
export JUST_SHELL := justfile_directory() / "scripts/build/just-shell.py"
set shell := ["python", "-c", 'import os, runpy; runpy.run_path(os.environ["JUST_SHELL"], run_name="__main__")']

# Display help without starting PowerShell.
[script("python")]
help:
    import subprocess
    import sys
    sys.exit(subprocess.run(["just", "-l"], check=False).returncode)

# Format the justfile and Rust code; --rust-package scopes Rust to one package.
[script("python")]
fmt *args:
    import os
    import runpy
    import sys
    from pathlib import Path

    script = str(Path(os.environ["KD4_JUST_ROOT"]) / "scripts/maintenance/format.py")
    sys.argv = [script, *sys.argv[1:]]
    runpy.run_path(script, run_name="__main__")

# Check the same formatting without modifying files.
[script("python")]
fmt-check *args:
    import os
    import runpy
    import sys
    from pathlib import Path

    script = str(Path(os.environ["KD4_JUST_ROOT"]) / "scripts/maintenance/format.py")
    sys.argv = [script, "--check", *sys.argv[1:]]
    runpy.run_path(script, run_name="__main__")

# Format everything: also Prettier targets, the Python SDK and the Python scripts. Add --check to only check.
[script("python")]
fmt-full *args:
    import os
    import runpy
    import sys
    from pathlib import Path

    script = str(Path(os.environ["KD4_JUST_ROOT"]) / "scripts/maintenance/format.py")
    sys.argv = [script, "--all", *sys.argv[1:]]
    runpy.run_path(script, run_name="__main__")

# First-time setup: check PowerShell, install the pinned toolchains and fetch the crates.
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

# Build with the full release profile, publish to LOCAL-KD and restart the Desktop app if needed.
[no-cd]
publish-local-codex-final *args:
    @powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $env:KD4_JUST_ROOT "scripts\install\publish-local-codex.ps1") -Concise -Profile release -CloseRunningTargetTimeoutSeconds 30 -ConfigureDesktopLocalCli -DesktopCliEnvironmentTarget User -PublishForkFrontend -RestartDesktopIfNeeded {args}

# Regular local rebuild/publish with release settings, no LTO and 16 codegen units.
[no-cd]
publish-local-codex-rebuild *args:
    @powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $env:KD4_JUST_ROOT "scripts\install\publish-local-codex.ps1") -Concise -Profile rebuild -CloseRunningTargetTimeoutSeconds 30 -ConfigureDesktopLocalCli -DesktopCliEnvironmentTarget User -PublishForkFrontend -RestartDesktopIfNeeded {args}

# Profile-guided build: -Stage Prepare, Train, Optimize, then Publish.
[no-cd]
publish-local-codex-pgo *args:
    @powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $env:KD4_JUST_ROOT "scripts\install\publish-local-codex-pgo.ps1") {args}

# Build the x64 and ARM64 release packages into _build.
[no-cd]
prepare-codex-release version:
    @python (Join-Path $env:KD4_JUST_ROOT "scripts\codex_package\build_codex_package.py") --target x86_64-pc-windows-msvc --cargo-profile release --release-version $args[1] --package-dir (Join-Path $env:KD4_JUST_ROOT "_build\packages\$($args[1])-x64") --release-dir (Join-Path $env:KD4_JUST_ROOT "_build\release\$($args[1])") --force; exit $LASTEXITCODE
    @python (Join-Path $env:KD4_JUST_ROOT "scripts\codex_package\build_codex_package.py") --target aarch64-pc-windows-msvc --cargo-profile release --release-version $args[1] --package-dir (Join-Path $env:KD4_JUST_ROOT "_build\packages\$($args[1])-arm64") --release-dir (Join-Path $env:KD4_JUST_ROOT "_build\release\$($args[1])") --force; exit $LASTEXITCODE

_sign-codex-release-preflight:
    if (-not (Get-Command cosign -ErrorAction SilentlyContinue)) { throw "cosign is required" }

_publish-codex-release-preflight:
    if ([string]::IsNullOrWhiteSpace($env:CODEX_RELEASE_CERTIFICATE_IDENTITY) -or [string]::IsNullOrWhiteSpace($env:CODEX_RELEASE_OIDC_ISSUER)) { throw "Set CODEX_RELEASE_CERTIFICATE_IDENTITY and CODEX_RELEASE_OIDC_ISSUER to the authorized Sigstore identity" }; if (-not (Get-Command gh -ErrorAction SilentlyContinue)) { throw "gh is required" }

# Dot-prefixed files in a release dir are packager state (publication locks), not assets.
[no-cd]
sign-codex-release version: _sign-codex-release-preflight (prepare-codex-release version)
    $releaseDir = (Join-Path $env:KD4_JUST_ROOT "_build\release\$($args[1])"); $unsignedAssets = @(Get-ChildItem -LiteralPath $releaseDir -File | Where-Object { $_.Name -notlike '*.sigstore.json' -and $_.Name -notlike '.*' }); if (!$unsignedAssets.Count) { throw 'No prepared release assets to sign' }; foreach ($asset in $unsignedAssets) { cosign sign-blob --yes --bundle "$($asset.FullName).sigstore.json" $asset.FullName; if ($LASTEXITCODE -ne 0) { throw "cosign failed for $($asset.Name)" } }

[no-cd]
publish-codex-release version: _publish-codex-release-preflight (sign-codex-release version)
    $releaseDir = (Join-Path $env:KD4_JUST_ROOT "_build\release\$($args[1])"); $tag = "rust-v$($args[1])"; $unsignedAssets = @(Get-ChildItem -LiteralPath $releaseDir -File | Where-Object { $_.Name -notlike '*.sigstore.json' -and $_.Name -notlike '.*' }); if (!$unsignedAssets.Count) { throw 'No prepared release assets to publish' }; $assets = @(foreach ($asset in $unsignedAssets) { $bundle = "$($asset.FullName).sigstore.json"; cosign verify-blob --bundle $bundle --certificate-identity $env:CODEX_RELEASE_CERTIFICATE_IDENTITY --certificate-oidc-issuer $env:CODEX_RELEASE_OIDC_ISSUER $asset.FullName | Out-Host; if ($LASTEXITCODE -ne 0) { throw "Sigstore verification failed for $($asset.Name)" }; $asset.FullName; $bundle }); gh release create $tag @assets --repo ikhdark/KD4 --verify-tag --title $tag; if ($LASTEXITCODE -ne 0) { throw "gh release create failed" }; $expected = @($assets | ForEach-Object { Split-Path -Leaf $_ } | Sort-Object); $actual = @(gh release view $tag --repo ikhdark/KD4 --json assets --jq '.assets[].name'); if ($LASTEXITCODE -ne 0) { throw "gh release view failed; published release inventory is unverified" }; if (Compare-Object $expected $actual -CaseSensitive) { throw "Published release inventory does not match the prepared assets" }

# Use "--" instead of a lane name to select it from the Cargo command.
cargo-lane lane *args:
    @$lane = $args[1]; if ($lane -eq "--") { $lane = "auto" }; python (Join-Path $env:KD4_JUST_ROOT "scripts\build\rust_build_status.py") run-lane --lane $lane -- @($args | Select-Object -Skip 2); exit $LASTEXITCODE

# Show the size of codex-rs/target.
[no-cd]
target-disk:
    @{python-recipe}

# Delete idle build lanes; add --dry-run for a preview.
[no-cd]
target-prune *args:
    @{python-recipe}

# List active and stale build lanes.
[no-cd]
lanes:
    @{python-recipe}

# `cargo check` for one package in its own lane.
check-lane package *args:
    @$forwarded_args = @($args | Select-Object -Skip 2); python (Join-Path $env:KD4_JUST_ROOT "scripts\build\rust_build_status.py") run-lane --lane $args[1] -- cargo check -p $args[1] @forwarded_args; exit $LASTEXITCODE

# `cargo clippy` for one package in its own lane.
clippy-lane package *args:
    @python (Join-Path $env:KD4_JUST_ROOT "scripts\build\rust_build_status.py") run-lane --lane $args[1] -- cargo clippy --keep-going -p $args[1] @($args | Select-Object -Skip 2); exit $LASTEXITCODE

# Typecheck the TypeScript SDK.
sdk-ts-check:
    pnpm --dir $env:KD4_JUST_ROOT --filter @openai/codex-sdk run typecheck

# Lint the Python SDK.
sdk-python-check:
    $env:UV_PROJECT_ENVIRONMENT = (Join-Path $env:KD4_JUST_ROOT ".cache/sdk-python-check"); uv sync --directory (Join-Path $env:KD4_JUST_ROOT "sdk/python") --group dev --no-install-package openai-codex-cli-bin; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }; uv run --directory (Join-Path $env:KD4_JUST_ROOT "sdk/python") --no-sync ruff check .; exit $LASTEXITCODE

# Check the codex-cli npm wrapper entrypoint for syntax errors.
[no-cd]
codex-cli-wrapper-check:
    node --check (Join-Path $env:KD4_JUST_ROOT "codex-cli/bin/codex.js")

# Regenerate the editor schema from ConfigToml.
write-config-schema:
    @just cargo-lane auto cargo run -p codex-core --bin codex-write-config-schema -- --out (Join-Path $env:KD4_JUST_ROOT "codex-rs/core/config.schema.json"); exit $LASTEXITCODE

# Fail if the checked-in editor schema differs from ConfigToml; do not write.
check-config-schema:
    @just cargo-lane auto cargo run -p codex-core --bin codex-write-config-schema -- --check --out (Join-Path $env:KD4_JUST_ROOT "codex-rs/core/config.schema.json"); exit $LASTEXITCODE

# Regenerate hook schema artifacts through the Rust workspace from any cwd.
write-hooks-schema:
    just cargo-lane auto cargo run --manifest-path (Join-Path $env:KD4_JUST_ROOT "codex-rs/Cargo.toml") -p codex-hooks --bin write_hooks_schema_fixtures; exit $LASTEXITCODE
