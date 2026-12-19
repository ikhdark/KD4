<#
.SYNOPSIS
Build, inspect, or publish a local KD4 CLI with its Code Mode host and vendored search helper.
.DESCRIPTION
Publishing can replace binaries, change Desktop routing, and restart Desktop.
Use just publish-local-codex-rebuild for regular rebuilds or
just publish-local-codex-final for the final release profile. Both recipes
select the editable Codex-Fork frontend. Direct calls without frontend
selection retain backend-only publishing and ordinary Desktop discovery.
.PARAMETER Profile
Defaults to release. Rebuild uses release settings except for LTO and codegen
parallelism. The pgo profile needs exactly one instrumentation or profile-data
input; use publish-local-codex-pgo.ps1 for the staged workflow.
.PARAMETER DryRun
Preview without building, staging, activating, or restarting.
.PARAMETER BuildOnly
Prepare only the backend bundle. Keep codex.exe, codex-code-mode-host.exe
and codex-rg.exe together when copying local builds. The CLI verifies the
helper against its build-time digest. Normal builds and publishes invoke Cargo;
only an explicit -SkipBuild may select previously built artifacts.
.PARAMETER SourceBundleManifest
Requires -SkipBuild. Use the external package's verified target, version and
digests instead of the local Cargo stamp. An authenticated inventory receipt
follows a replaced bundle. An already-current pair and its receipt stay put.
.PARAMETER RustyV8Archive
Use an existing archive. The publisher also checks the Cargo cache and
RUSTY_V8_ARCHIVE; it does not download a missing archive by default.
.PARAMETER PublishForkFrontend
Use the editable frontend and its executable, not the Store app. Frontend
deployment uses its own release-history and rollback safeguards. Close the
fork before deployment. A later backend failure does not undo frontend installation.
.PARAMETER ForkRoot
Override the default sibling Codex-Fork checkout.
.PARAMETER LocalCodexHome
Desktop routing uses this fork home (CODEX_LOCAL_CODEX_HOME or Desktop LOCAL-KD
by default), not the upstream profile. No profiles or user data are migrated.
.PARAMETER Force
Can interrupt processes across all homes sharing the executable paths. Does not
bypass the frontend installer guard. Normally close affected bundle processes
and, if restarting, Desktop before publishing.
.PARAMETER AllowRunningTarget
Skips bundle-process shutdown; does not authorize stopping Desktop or bypass file locks.
.NOTES
If a previous installation's rollback bundle is missing, restore it through
manual recovery. Do not delete the retained transaction journal.
#>
[CmdletBinding()]
param(
    [switch]$DryRun,
    # The just recipe opts into compact status; -Verbose restores all proof output.
    [switch]$Concise,
    [switch]$SkipBuild,
    [switch]$NoSccache,
    [switch]$BuildOnly,

    [ValidateSet("dev", "rebuild", "release", "pgo")]
    [string]$Profile = "release",
    [string]$PgoGenerateDirectory,
    [string]$PgoProfileData,
    [switch]$PrintBuiltCodexPath,
    [string]$RepoRoot,
    [string]$SourceExe,
    [string]$SourceCodeModeHostExe,
    [string]$SourceBundleManifest,
    [string]$InstallDir = $env:CODEX_LOCAL_PUBLISH_DIR,
    [string]$BackupDir,


    [switch]$FailOnStaleSourceBuild,

    [switch]$AllowRustyV8Download,
    [string]$RustyV8Archive,
    [switch]$ConfigureDesktopLocalCli,
    [switch]$PublishForkFrontend,
    [string]$ForkRoot,
    [switch]$RestartDesktop,
    [switch]$RestartDesktopIfNeeded,
    # Explicitly permit stopping live runtime/Desktop processes across homes.
    [switch]$Force,
    [ValidateSet("User", "Process")]
    [string]$DesktopCliEnvironmentTarget = "User",
    [string]$LocalCodexHome = $env:CODEX_LOCAL_CODEX_HOME,
    [string]$LocalCodexSqliteHome = $env:CODEX_LOCAL_CODEX_SQLITE_HOME,
    [switch]$AllowRunningTarget,
    [ValidateRange(1, 120)]
    [int]$CloseRunningTargetTimeoutSeconds = 10,
    [switch]$ImportOnly
)

# Relative path parameters intentionally resolve against the caller's current directory.
Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

$CodexDesktopPackageName = "OpenAI.Codex"
$CodexDesktopAppId = "OpenAI.Codex_2p2nqsd0c76g0!App"
$script:CodexDesktopPackageCacheResolved = $false
$script:CodexDesktopPackageCache = $null
. (Join-Path $PSScriptRoot "../build/common-rust-env.ps1")

# Hashing helpers.
function Get-FileSha256 {
    param(
        [string]$Path
    )

    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        return "<missing>"
    }

    $stream = $null
    $sha256 = $null
    try {
        $stream = [IO.File]::Open(
            $Path,
            [IO.FileMode]::Open,
            [IO.FileAccess]::Read,
            [IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete
        )
        $sha256 = [Security.Cryptography.SHA256]::Create()
        $hash = $sha256.ComputeHash($stream)
        return [BitConverter]::ToString($hash).Replace("-", "").ToLowerInvariant()
    }
    finally {
        if ($null -ne $stream) {
            $stream.Dispose()
        }
        if ($null -ne $sha256) {
            $sha256.Dispose()
        }
    }
}

# Proof, freshness, and local-build inspection helpers.

$script:LocalPublishContentHashCache = @{}
# Workspace and vendored roots cover local workspace members, path dependencies
# and patches. Use this same Git scope for embedded dirty metadata.
$script:LocalPublishBuildInputPathspec = @(
    "codex-rs", "third_party", "scripts/build", "scripts/common", ".cargo", "rust-toolchain", "rust-toolchain.toml",
    "scripts/install/publish-local-codex.ps1", "scripts/install/publish-local-codex-pgo.ps1", "justfile",
    ":(exclude)codex-rs/target", ":(exclude)codex-rs/codex-rs/target", ":(glob,exclude)third_party/*/target/**"
)
$script:LocalPublishBuildTargetCache = @{}

function Get-TextSha256 {
    param([string]$Value)

    $sha256 = [Security.Cryptography.SHA256]::Create()
    try {
        $bytes = [Text.UTF8Encoding]::new($false).GetBytes($Value)
        return [BitConverter]::ToString($sha256.ComputeHash($bytes)).Replace("-", "").ToLowerInvariant()
    }
    finally {
        $sha256.Dispose()
    }
}

function Get-VerifiedFileHashObservation {
    param(
        [string]$Path,
        [System.IO.FileInfo]$Before
    )

    $stream = $null
    $sha256 = $null
    try {
        $stream = [IO.File]::Open(
            $Path,
            [IO.FileMode]::Open,
            [IO.FileAccess]::Read,
            [IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete
        )
        if ($stream.Length -ne $Before.Length) {
            return $null
        }
        $sha256 = [Security.Cryptography.SHA256]::Create()
        $hash = [BitConverter]::ToString(
            $sha256.ComputeHash($stream)
        ).Replace("-", "").ToLowerInvariant()
    }
    finally {
        if ($null -ne $stream) {
            $stream.Dispose()
        }
        if ($null -ne $sha256) {
            $sha256.Dispose()
        }
    }

    $after = [System.IO.FileInfo]::new($Path)
    $after.Refresh()
    if (
        -not $after.Exists -or
        $Before.Length -ne $after.Length -or
        $Before.LastWriteTimeUtc.Ticks -ne $after.LastWriteTimeUtc.Ticks
    ) {
        return $null
    }
    return [pscustomobject]@{
        Length = $after.Length
        LastWriteTimeUtcTicks = $after.LastWriteTimeUtc.Ticks
        Sha256 = $hash
    }
}

function Get-LocalPublishCargoConfigPaths {
    param([string]$CodexRs)

    for ($directory = [IO.Path]::GetFullPath($CodexRs); $directory; $directory = [IO.Path]::GetDirectoryName($directory)) {
        Join-Path $directory ".cargo/config"
        Join-Path $directory ".cargo/config.toml"
    }
    $cargoHome = if ($env:CARGO_HOME) {
        if ([IO.Path]::IsPathRooted($env:CARGO_HOME)) { $env:CARGO_HOME } else { Join-Path $CodexRs $env:CARGO_HOME }
    }
    elseif ($env:USERPROFILE) { Join-Path $env:USERPROFILE ".cargo" }
    if ($cargoHome) {
        Join-Path $cargoHome "config"
        Join-Path $cargoHome "config.toml"
    }
}

function Add-LocalPublishCargoConfigFingerprint {
    param([string]$Path, [System.Collections.Specialized.OrderedDictionary]$Configs, [switch]$Optional,
        [switch]$VerifySelection, [System.Collections.Generic.List[string]]$TargetSelection)

    $pathKey = [IO.Path]::GetFullPath($Path)
    if ($Configs.Contains($pathKey)) { return }
    if (-not [IO.File]::Exists($pathKey)) {
        if (-not $Optional -or [IO.Directory]::Exists($pathKey)) {
            throw "Missing or invalid Cargo configuration input: $pathKey"
        }
        $Configs[$pathKey] = "<missing>"
        return
    }

    # Resolve include paths from the exact bytes being fingerprinted. Reject
    # unsupported spellings rather than silently omitting an input.
    $bytes = [IO.File]::ReadAllBytes($pathKey)
    $sha256 = [Security.Cryptography.SHA256]::Create()
    try { $Configs[$pathKey] = [BitConverter]::ToString($sha256.ComputeHash($bytes)).Replace("-", "").ToLowerInvariant() }
    finally { $sha256.Dispose() }
    $contents = [Text.UTF8Encoding]::new($false, $true).GetString($bytes).TrimStart([char]0xfeff)
    $contents = $contents -creplace '(?m)^[ \t]*#[^\r\n]*', ''
    $key = '[ \t]*(?:include|"include"|''include'')'
    $pathValue = '(?:"(?<path>[^"\\\r\n]+)"|''(?<path>[^''\r\n]+)'')'
    $record = '\{\s*path\s*=\s*' + $pathValue + '(?:\s*,\s*optional\s*=\s*(?<optional>true|false))?\s*\}'
    $item = '(?:' + $pathValue + '|' + $record + ')'
    $gap = '(?:[ \t\r\n]|#[^\r\n]*)*'
    $assignment = '(?m)^' + $key + '[ \t]*=[ \t]*(?<items>' + $pathValue +
        '|\[' + $gap + '(?:' + $item + '(?:' + $gap + ',' + $gap + $item + ')*' + $gap + ',?' + $gap + ')?\])' +
        '[ \t]*(?:#[^\r\n]*)?\r?$'
    $declarations = [regex]::Matches($contents, '(?m)^' + $key + '(?=[ \t]*[=.])')
    $includeEntries = [regex]::Matches($contents, $assignment)
    if ($declarations.Count -ne $includeEntries.Count -or $contents -cmatch '\\[uU][0-9a-fA-F]') {
        throw "Cannot establish the Cargo configuration include graph at $pathKey."
    }
    if ($VerifySelection) { Add-PublishCargoConfigSelection -Path $pathKey -Contents $contents -TargetSelection $TargetSelection }
    foreach ($include in $includeEntries) {
        # Strip comments without interpreting '#' inside a path string.
        $items = [regex]::Replace($include.Groups["items"].Value, '"[^"\r\n]*"|''[^''\r\n]*''|#[^\r\n]*',
            { param($token) if ($token.Value.StartsWith("#")) { "" } else { $token.Value } })
        foreach ($entry in [regex]::Matches($items, '(?:' + $record + '|' + $pathValue + ')')) {
            $includePath = $entry.Groups["path"].Value
            if (-not [IO.Path]::IsPathRooted($includePath)) {
                $includePath = [IO.Path]::Combine([IO.Path]::GetDirectoryName($pathKey), $includePath)
            }
            Add-LocalPublishCargoConfigFingerprint -Path $includePath -Configs $Configs -Optional:($entry.Groups["optional"].Value -ceq "true") `
                -VerifySelection:$VerifySelection -TargetSelection $TargetSelection
        }
    }
}

function Get-LocalPublishCompilerPath {
    $compiler = if ($env:RUSTC) { $env:RUSTC } elseif ($env:CARGO_BUILD_RUSTC) { $env:CARGO_BUILD_RUSTC } else { "rustc" }
    $command = Get-Command $compiler -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($null -eq $command) { throw "Could not resolve the local publish compiler: $compiler" }
    return $command.Path
}

function Add-PublishCargoConfigSelection {
    param([string]$Path, [string]$Contents, [System.Collections.Generic.List[string]]$TargetSelection)

    # Track literal Windows target declarations from the same configuration
    # graph used in the build receipt. Decline differing declarations rather
    # than guess at precedence between configs/includes; Cargo can merge arrays.
    $build = '(?:build|"build"|''build'')'
    $table = '(?m)^[ \t]*\[[ \t]*' + $build + '[ \t]*\](?<body>(?s:.*?))(?=^[ \t]*\[[^\r\n\]]+\][ \t]*(?:#[^\r\n]*)?\r?$|\z)'
    $inline = '(?m)^[ \t]*' + $build + '[ \t]*=[ \t]*\{(?<body>[^\r\n]*)\}'
    foreach ($name in @("target", "rustc")) {
        if ($name -eq "target" -and $null -eq $TargetSelection) { continue }
        $member = '(?:' + $name + '|"'+ $name + '"|''' + $name + ''')[ \t]*=[ \t]*'
        $values = [System.Collections.Generic.List[string]]::new()
        foreach ($match in [regex]::Matches($Contents, '(?m)^[ \t]*' + $build + '[ \t]*\.[ \t]*' + $member + '(?<value>[^\r\n#]*)')) {
            $values.Add($match.Groups["value"].Value.Trim())
        }
        foreach ($tableMatch in [regex]::Matches($Contents, $table)) {
            foreach ($match in [regex]::Matches($tableMatch.Groups["body"].Value, '(?m)^[ \t]*' + $member + '(?<value>[^\r\n#]*)')) {
                $values.Add($match.Groups["value"].Value.Trim())
            }
        }
        foreach ($inlineMatch in [regex]::Matches($Contents, $inline)) {
            foreach ($match in [regex]::Matches($inlineMatch.Groups["body"].Value, '(?:^|,)[ \t]*' + $member + '(?<value>\[[^\]\r\n]*\]|[^,\r\n]+)')) {
                $values.Add($match.Groups["value"].Value.Trim())
            }
        }
        if ($values.Count -gt 0 -and $name -eq "rustc" -and -not ($env:RUSTC -or $env:CARGO_BUILD_RUSTC)) {
            throw "Cargo config build.rustc requires an explicit RUSTC or CARGO_BUILD_RUSTC for publisher compiler proof. Config: $Path"
        }
        if ($name -eq "target") {
            $literal = '(?:"(?<triple>x86_64-pc-windows-msvc|aarch64-pc-windows-msvc)"|''(?<triple>x86_64-pc-windows-msvc|aarch64-pc-windows-msvc)'')'
            foreach ($value in $values) {
                $match = [regex]::Match($value, '^(?:' + $literal + '|\[\s*' + $literal + '\s*,?\s*\])$')
                if (-not $match.Success) {
                    throw "Unsupported Cargo config build.target in $Path. Publisher requires one literal Windows MSVC target."
                }
                $TargetSelection.Add($match.Groups["triple"].Value)
            }
        }
    }
}

function Resolve-PublishCargoConfigTarget {
    param([System.Collections.Generic.List[string]]$TargetSelection)

    $distinct = @($TargetSelection | Sort-Object -CaseSensitive -Unique)
    if ($distinct.Count -gt 1) {
        throw "Ambiguous Cargo config build.target declarations: $($distinct -join ', '). Select a single Windows MSVC target."
    }
    if ($distinct.Count -eq 1) { return $distinct[0] }
}

function Get-LocalPublishToolFileIdentity {
    param([string]$Command)

    # Bind the executable selected from the build working directory, without
    # invoking arbitrary wrappers or assuming a custom linker accepts --version.
    $tool = Get-Command $Command -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($null -eq $tool) { return [ordered]@{ status = "not resolved" } }
    return [ordered]@{ path = $tool.Path; sha256 = Get-FileSha256 -Path $tool.Path }
}

function Get-LocalPublishBuildRecipeFingerprint {
    param([string]$RepoRoot)

    $codexRs = Join-Path $RepoRoot "codex-rs"
    $identity = [ordered]@{
        schemaVersion = 7
        command = "cargo build -p codex-cli -p codex-code-mode-host --profile <profile>"
        searchCommand = "cargo build --locked --manifest-path third_party/ripgrep/Cargo.toml --bin rg --release"
        noSccache = [bool]$NoSccache
        cargo = $null
        rustc = $null
        linker = [ordered]@{}
        wrappers = [ordered]@{}
        environment = [ordered]@{}
        cargoConfig = [ordered]@{}
        nativeArchive = $null
        pgo = Get-LocalPublishPgoConfiguration -RepoRoot $RepoRoot -Profile $Profile `
            -GenerateDirectory $PgoGenerateDirectory -ProfileData $PgoProfileData
    }
    # Resolve the publisher's fallback from the same location as the build.
    $linkerPath = Get-CodexRustLldLinkPath
    # Probe from codex-rs so rustup resolves the toolchain (rust-toolchain.toml
    # and directory overrides) the publish build uses. Hash stdout only: rustup
    # progress on stderr is not toolchain identity, and Windows PowerShell 5.1
    # would promote redirected stderr to a terminating error under Stop.
    Push-Location -LiteralPath $codexRs
    $compilerHost = $null
    try {
        foreach ($tool in @(
                [pscustomobject]@{ Name = "cargo"; Command = "cargo"; Arguments = @("--version", "--verbose") },
                [pscustomobject]@{ Name = "rustc"; Command = (Get-LocalPublishCompilerPath); Arguments = @("-Vv") }
            )) {
            $commandPath = if ($tool.Name -eq "cargo") {
                Get-CodexRustCargoPath
            }
            elseif (-not [string]::IsNullOrWhiteSpace($tool.Command)) {
                $application = Get-Command $tool.Command -CommandType Application -ErrorAction SilentlyContinue |
                    Select-Object -First 1
                if ($null -ne $application) { $application.Path }
            }
            if (-not $commandPath) {
                throw "Could not resolve local publish tool: $($tool.Name)"
            }
            $probe = Invoke-CodexPublishProbe -Executable $commandPath -Arguments $tool.Arguments
            if ($probe.ExitCode -ne 0 -or [string]::IsNullOrWhiteSpace($probe.Stdout)) {
                throw "Could not identify local publish tool $($tool.Name): $($probe.Stderr)"
            }
            $identity[$tool.Name] = [ordered]@{
                path = [IO.Path]::GetFullPath($commandPath)
                versionSha256 = Get-TextSha256 -Value (($probe.Stdout -creplace '\r\n',"`n").Trim())
            }
            if ($tool.Name -eq "cargo") {
                # All overlays report the same pinned upstream version. The
                # launcher alone does not identify the Cargo that did the work.
                $identity.cargo.sha256 = Get-CachedLocalPublishFileSha256 -Path $commandPath -ForceRefresh
                if (-not (Test-Sha256Text $identity.cargo.sha256)) {
                    throw "Could not bind local publish Cargo bytes: $commandPath"
                }
                $bin = [IO.Path]::GetDirectoryName($identity.cargo.path)
                $payload = [IO.Path]::Combine($bin, "cargo-real.exe")
                $locator = [IO.Path]::Combine($bin, "rustup-path.txt")
                if ([IO.File]::Exists($payload) -or [IO.File]::Exists($locator)) {
                    $identity.cargo.payloadSha256 = Get-CachedLocalPublishFileSha256 -Path $payload -ForceRefresh
                    $identity.cargo.locatorSha256 = Get-CachedLocalPublishFileSha256 -Path $locator -ForceRefresh
                    if (-not (Test-Sha256Text $identity.cargo.payloadSha256) -or
                        -not (Test-Sha256Text $identity.cargo.locatorSha256)) {
                        throw "Could not bind local publish Cargo dispatcher inputs: $bin"
                    }
                }
            }
            elseif ($tool.Name -eq "rustc") {
                $identity.rustc.sha256 = Get-FileSha256 -Path $commandPath
                $hostLine = [regex]::Match($probe.Stdout, '(?m)^host:[ \t]*(\S+)')
                if (-not (Test-Sha256Text $identity.rustc.sha256) -or -not $hostLine.Success) {
                    throw "Could not bind local publish compiler bytes and target: $commandPath"
                }
                $compilerHost = $hostLine.Groups[1].Value
            }
        }
        if (-not $NoSccache -and $Profile -ne "pgo") {
            foreach ($name in @("RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER")) {
                $wrapper = Get-CodexRustDirectCompilerWrapper -Name $name
                if ($wrapper) { $identity.wrappers[$name] = Get-LocalPublishToolFileIdentity -Command $wrapper }
            }
        }

        # Cross builds can link both host build tools and target executables.
        # An explicit linker wins over the auto-detected lld-link for each triple.
        $target = Get-LocalPublishBuildTarget -RepoRoot $RepoRoot -Profile $Profile
        $defaultLinker = $null
        foreach ($triple in @($compilerHost, $target) | Select-Object -Unique) {
            if (-not $triple) { continue }
            $name = "CARGO_TARGET_$($triple.Replace('-', '_').ToUpperInvariant())_LINKER"
            $configured = [Environment]::GetEnvironmentVariable($name, "Process")
            if ([string]::IsNullOrWhiteSpace($configured)) {
                if (-not $linkerPath -or $triple -notin @("x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc")) {
                    $identity.linker[$name] = [ordered]@{ status = "no publisher linker override" }
                    continue
                }
                $configured = $linkerPath
            }
            if ($null -ne $defaultLinker -and $configured -eq $linkerPath) {
                $identity.linker[$name] = $defaultLinker
                continue
            }
            $selected = Get-LocalPublishToolFileIdentity -Command $configured
            if ($linkerPath -and $configured -eq $linkerPath -and -not $selected["path"]) {
                throw "Could not resolve local publish linker: $linkerPath"
            }
            if ($linkerPath -and $selected["path"] -eq $linkerPath) {
                # Just may have populated the override itself. Keep the version
                # probe: a Scoop shim can stay byte-identical while LLVM changes.
                $probe = Invoke-CodexPublishProbe -Executable $selected.path -Arguments @("--version")
                if ($probe.ExitCode -ne 0 -or [string]::IsNullOrWhiteSpace($probe.Stdout)) {
                    throw "Could not identify local publish linker: $($probe.Stderr)"
                }
                $selected["versionSha256"] = Get-TextSha256 -Value (($probe.Stdout -creplace '\r\n',"`n").Trim())
                $defaultLinker = $selected
            }
            $identity.linker[$name] = $selected
        }
    }
    finally { Pop-Location }
    # Ignore presentation and overridden publish inputs; retain other CARGO_*
    # values conservatively. The cc/cmake compiler and flag variables (including
    # cc's HOST_/TARGET_ and per-target
    # forms) feed the vendored C builds; the rest are compiler, build-script,
    # and compile-time inputs outside those namespaces.
    $ignoredEnvironmentNames = @("CARGO_TARGET_DIR", "CARGO_TERM_COLOR")
    if ($NoSccache -or $Profile -eq "pgo") {
        $ignoredEnvironmentNames += @(
            "RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER", "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"
        )
    }
    $environmentNames = @(
        Get-ChildItem Env: | Where-Object {
            $_.Name -notin $ignoredEnvironmentNames -and (
                $_.Name -like "CARGO_*" -or
                $_.Name -match "^(HOST_|TARGET_)?(CC|CXX|AR|CFLAGS|CXXFLAGS|ARFLAGS)(_.+)?$" -or
                $_.Name -like "CMAKE_*" -or
                $_.Name -like "*V8*" -or
                $_.Name -in @("RUSTC", "RUSTC_BOOTSTRAP", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER", "RUSTFLAGS", "RUSTUP_TOOLCHAIN", "RUSTUP_HOME", "CODEX_RELEASE_VERSION", "SOURCE_DATE_EPOCH")
            )
        } | Select-Object -ExpandProperty Name | Sort-Object -Unique
    )
    foreach ($name in $environmentNames) {
        $identity.environment[$name] = Get-TextSha256 -Value ([string][Environment]::GetEnvironmentVariable($name, "Process"))
    }
    $selectedArchive = if (-not [string]::IsNullOrWhiteSpace($RustyV8Archive)) { $RustyV8Archive } else { $env:RUSTY_V8_ARCHIVE }
    if ([string]::IsNullOrWhiteSpace($selectedArchive) -and -not (Test-TruthyEnvValue -Value $env:V8_FROM_SOURCE)) {
        # Use the same cache selection as the build, including short-name cache
        # precedence and Cargo-relative CARGO_HOME. Hash bytes, not timestamps.
        $target = Get-LocalPublishBuildTarget -RepoRoot $RepoRoot -Profile $Profile
        if (-not $target) { $target = $compilerHost }
        $cache = Get-RustyV8ArchiveCacheInfo -RepoRoot $RepoRoot -Target $target
        if ($null -ne $cache) {
            $archiveHash = if ($cache.SelectedSha256) { $cache.SelectedSha256 } elseif (Test-Path -LiteralPath $cache.Path -PathType Leaf) {
                Get-FileSha256 -Path $cache.Path
            }
            else {
                # Downloads are pinned to this same checksum by the build.
                # This permits initial cache population without treating it as
                # source drift; without checksum metadata we fail closed.
                $cache.ExpectedChecksum
            }
            $identity.nativeArchive = [ordered]@{ selector = $cache.Url; sha256 = $archiveHash }
        }
    }
    if (-not [string]::IsNullOrWhiteSpace($selectedArchive)) {
        if ($selectedArchive -match '^[A-Za-z][A-Za-z0-9+.-]*://') {
            $identity.nativeArchive = @{ selector = $selectedArchive; sha256 = $env:RUSTY_V8_ARCHIVE_SHA256 }
        }
        else {
            $archiveLocator = if (-not [string]::IsNullOrWhiteSpace($RustyV8Archive) -or [IO.Path]::IsPathRooted($selectedArchive)) { $selectedArchive } else { Join-Path $codexRs $selectedArchive }
            $archivePath = [IO.Path]::GetFullPath($archiveLocator)
            $identity.nativeArchive = [ordered]@{
                path = $archivePath
                sha256 = if (Test-Path -LiteralPath $archivePath -PathType Leaf) { Get-FileSha256 -Path $archivePath } else { 'unavailable' }
            }
        }
    }
    # Follow Cargo's include graph from the same discovery roots as the child.
    $targetSelection = if ($null -eq $env:CARGO_BUILD_TARGET -and $Profile -ne "pgo") { ,([System.Collections.Generic.List[string]]::new()) }
    foreach ($configPath in (Get-LocalPublishCargoConfigPaths -CodexRs $codexRs)) {
        Add-LocalPublishCargoConfigFingerprint -Path $configPath -Configs $identity.cargoConfig -Optional `
            -VerifySelection -TargetSelection $targetSelection
    }
    if ($null -ne $targetSelection -and
        (Resolve-PublishCargoConfigTarget -TargetSelection $targetSelection) -cne (Get-LocalPublishBuildTarget -RepoRoot $RepoRoot -Profile $Profile)) {
        throw "Cargo config build.target changed while preparing publication; rerun publish."
    }
    return Get-TextSha256 -Value ($identity | ConvertTo-Json -Depth 6 -Compress)
}

function Get-RepoRoot {
    param(
        [AllowNull()]
        [string]$Override
    )

    if (-not [string]::IsNullOrWhiteSpace($Override)) {
        return [System.IO.Path]::GetFullPath($Override)
    }

    return [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot "../.."))
}

function Resolve-AbsolutePath {
    param(
        [string]$Path
    )

    if ([string]::IsNullOrWhiteSpace($Path)) {
        throw "Path cannot be empty."
    }

    return [System.IO.Path]::GetFullPath($Path)
}

function Get-DefaultInstallDir {
    if (-not [string]::IsNullOrWhiteSpace($env:CODEX_LOCAL_PUBLISH_DIR)) {
        return [System.IO.Path]::GetFullPath($env:CODEX_LOCAL_PUBLISH_DIR)
    }

    if ([string]::IsNullOrWhiteSpace($env:USERPROFILE)) {
        throw "USERPROFILE is not set. Pass -InstallDir explicitly."
    }

    return [System.IO.Path]::GetFullPath(
        (Join-Path $env:USERPROFILE "Desktop\LOCAL-KD\bin")
    )
}

function ConvertTo-BundleIdentityJsonString {
    param([string]$Value)

    # Match the package producer's json.dumps(..., ensure_ascii=True), not
    # PowerShell's version-dependent Unicode/HTML escaping. UTF-16 surrogate
    # pairs deliberately become two \u escapes, as Python serializes them.
    $encoded = [Text.StringBuilder]::new()
    [void]$encoded.Append('"')
    foreach ($character in $Value.ToCharArray()) {
        $code = [int]$character
        $escaped = switch ($code) {
            8 { '\b' }
            9 { '\t' }
            10 { '\n' }
            12 { '\f' }
            13 { '\r' }
            34 { '\"' }
            92 { '\\' }
            default {
                if ($code -lt 32 -or $code -gt 126) { '\u' + $code.ToString('x4') }
                else { [string]$character }
            }
        }
        [void]$encoded.Append($escaped)
    }
    [void]$encoded.Append('"')
    return $encoded.ToString()
}

function Resolve-ManifestBuildReceipt {
    param(
        [object]$Entry,
        [hashtable]$RoleDigests,
        [hashtable]$RoleSizes
    )

    # Keep the managed producer's receipt unchanged. An inventory digest binds
    # the sidecar bytes; the output rows must also bind to the files we stage.
    $stream = [IO.File]::OpenRead($Entry.Path)
    try {
        if ($stream.Length -gt 4MB) {
            throw "Source bundle build receipt exceeds the 4 MiB read bound."
        }
        $sha256 = [Security.Cryptography.SHA256]::Create()
        try { $digest = [BitConverter]::ToString($sha256.ComputeHash($stream)).Replace("-", "").ToLowerInvariant() }
        finally { $sha256.Dispose() }
        if ($digest -cne $Entry.Sha256) {
            throw "Source bundle build receipt changed after manifest verification."
        }
        $stream.Position = 0
        $reader = [IO.StreamReader]::new($stream)
        try { $receipt = $reader.ReadToEnd() | ConvertFrom-Json }
        finally { $reader.Dispose() }
    }
    finally {
        $stream.Dispose()
    }

    if ([string]$receipt.version -cne "1" -or [string]$receipt.exitCode -cne "0" -or
        -not (Test-Sha256Text $receipt.sourceManifest.sha256) -or
        -not $receipt.buildContext -or -not $receipt.rustc -or -not $receipt.command) {
        throw "Source bundle build receipt is missing successful managed build identities."
    }
    $installedNames = @{
        "entrypoint" = "codex.exe"
        "code-mode-host" = "codex-code-mode-host.exe"
    }
    if ($RoleDigests.ContainsKey("ripgrep")) { $installedNames["ripgrep"] = "codex-rg.exe" }
    foreach ($role in $installedNames.Keys) {
        $name = $installedNames[$role]
        $matchesByName = @($receipt.binaries | Where-Object { $_.name -ieq $name })
        if ($matchesByName.Count -ne 1 -or
            [string]$matchesByName[0].sha256 -cne $RoleDigests[$role] -or
            [long]$matchesByName[0].bytes -ne $RoleSizes[$role]) {
            throw "Source bundle build receipt does not name the verified publication bytes of $name."
        }
    }
    return $Entry
}

function Get-PeMachine {
    param([string]$Path)

    $stream = $null
    $reader = $null
    try {
        $stream = [IO.File]::OpenRead($Path)
        $reader = [IO.BinaryReader]::new($stream)
        if ($stream.Length -lt 64 -or $reader.ReadUInt16() -ne 0x5A4D) {
            return $null
        }
        $stream.Position = 0x3C
        $peOffset = $reader.ReadUInt32()
        if ($peOffset -gt $stream.Length - 6) {
            return -1
        }
        $stream.Position = $peOffset
        if ($reader.ReadUInt32() -ne 0x00004550) {
            return -1
        }
        return [int]$reader.ReadUInt16()
    }
    catch {
        return -1
    }
    finally {
        if ($null -ne $reader) { $reader.Dispose() }
        elseif ($null -ne $stream) { $stream.Dispose() }
    }
}

function Resolve-SourceBundleManifest {
    param([string]$ManifestPath)

    $resolvedManifest = Resolve-AbsolutePath $ManifestPath
    if (-not (Test-Path -LiteralPath $resolvedManifest -PathType Leaf)) {
        throw "Source bundle manifest does not exist: $resolvedManifest"
    }
    $root = Split-Path -Parent $resolvedManifest
    $metadata = Get-Content -LiteralPath $resolvedManifest -Raw | ConvertFrom-Json
    if (
        ($metadata.layoutVersion -isnot [int] -and $metadata.layoutVersion -isnot [long]) -or
        $metadata.layoutVersion -ne 4 -or
        [string]::IsNullOrWhiteSpace([string]$metadata.version) -or
        [string]$metadata.bundleId -cnotmatch "^[0-9a-f]{64}$" -or
        $null -eq $metadata.buildIdentity -or
        $null -eq $metadata.files
    ) {
        throw "Source bundle manifest is missing the versioned build identity contract."
    }
    # Match the standalone installer: emulated PowerShell still publishes
    # the native OS payload, not the shell's process architecture.
    $architecture = [Runtime.InteropServices.RuntimeInformation]::OSArchitecture
    $hostTarget = switch ($architecture) {
        "X64" { "x86_64-pc-windows-msvc" }
        "Arm64" { "aarch64-pc-windows-msvc" }
        default { throw "Unsupported publisher architecture: $architecture" }
    }
    $expectedMachine = if ($architecture -eq "Arm64") { 0xAA64 } else { 0x8664 }
    if ([string]$metadata.target -cne $hostTarget) {
        throw "Source bundle target mismatch: expected $hostTarget, got $($metadata.target)."
    }

    $rolePaths = @{}
    $roleDigests = @{}
    $roleSizes = @{}
    $receiptEntries = @{}
    $canonicalInventory = @()
    foreach ($file in @($metadata.files)) {
        $relative = [string]$file.path
        $role = [string]$file.role
        if (
            [string]::IsNullOrWhiteSpace($relative) -or
            $relative -match "(^|[\\/])\.\.([\\/]|$)" -or
            [string]::IsNullOrWhiteSpace($role)
        ) {
            throw "Source bundle manifest contains an unsafe file entry."
        }
        $path = Join-Path $root ($relative.Replace("/", [IO.Path]::DirectorySeparatorChar))
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
            throw "Source bundle file is missing: $relative"
        }
        $digest = Get-FileSha256 -Path $path
        if ([long]$file.size -ne (Get-Item -LiteralPath $path).Length -or [string]$file.sha256 -cne $digest) {
            throw "Source bundle file digest mismatch: $relative"
        }
        if (($role -in @("entrypoint", "code-mode-host") -or [IO.Path]::GetExtension($path) -ieq ".exe") -and
            (Get-PeMachine -Path $path) -ne $expectedMachine) {
            throw "Source bundle file is not a PE executable for ${hostTarget}: $relative"
        }
        if ($role -in @("entrypoint", "code-mode-host")) {
            if ($rolePaths.ContainsKey($role)) {
                throw "Source bundle manifest contains duplicate role: $role"
            }
            $rolePaths[$role] = $path
            $roleDigests[$role] = [string]$file.sha256
            $roleSizes[$role] = [long]$file.size
        }
        if ([IO.Path]::GetFileName($path) -ieq "build-receipt.json") {
            $receiptPath = [IO.Path]::GetFullPath($path)
            if ($receiptEntries.ContainsKey($receiptPath)) {
                throw "Source bundle manifest contains a duplicate build receipt entry: $relative"
            }
            $receiptEntries[$receiptPath] = [pscustomobject]@{ Path = $receiptPath; Sha256 = $digest }
        }
        $canonicalInventory += '{"path":' + (ConvertTo-BundleIdentityJsonString $relative) +
            ',"role":' + (ConvertTo-BundleIdentityJsonString $role) +
            ',"sha256":' + (ConvertTo-BundleIdentityJsonString ([string]$file.sha256)) +
            ',"size":' + ([long]$file.size).ToString([Globalization.CultureInfo]::InvariantCulture) + '}'
    }
    $canonicalJson = '[' + ($canonicalInventory -join ',') + ']'
    $sha256 = [Security.Cryptography.SHA256]::Create()
    try {
        $bundleBytes = [Text.Encoding]::UTF8.GetBytes($canonicalJson)
        $expectedBundleId = ([BitConverter]::ToString($sha256.ComputeHash($bundleBytes))).Replace("-", "").ToLowerInvariant()
    } finally {
        $sha256.Dispose()
    }
    if ([string]$metadata.bundleId -cne $expectedBundleId) {
        throw "Source bundle identity does not match its canonical file inventory."
    }
    foreach ($role in @("entrypoint", "code-mode-host")) {
        if (-not $rolePaths.ContainsKey($role)) {
            throw "Source bundle manifest is missing required role: $role"
        }
    }
    $receiptPath = Join-Path ([IO.Path]::GetDirectoryName([IO.Path]::GetFullPath($rolePaths["entrypoint"]))) "build-receipt.json"
    $buildReceipt = if ($receiptEntries.ContainsKey($receiptPath)) {
        Resolve-ManifestBuildReceipt -Entry $receiptEntries[$receiptPath] -RoleDigests $roleDigests -RoleSizes $roleSizes
    }
    return [pscustomobject]@{
        Version = [string]$metadata.version
        Target = [string]$metadata.target
        BundleId = [string]$metadata.bundleId
        RoleDigests = $roleDigests
        BuildReceipt = $buildReceipt
        Codex = $rolePaths["entrypoint"]
        CodeModeHost = $rolePaths["code-mode-host"]
    }
}

function Get-DefaultLocalCodexHome {
    if (-not [string]::IsNullOrWhiteSpace($env:CODEX_LOCAL_CODEX_HOME)) {
        return [System.IO.Path]::GetFullPath($env:CODEX_LOCAL_CODEX_HOME)
    }

    if ([string]::IsNullOrWhiteSpace($env:USERPROFILE)) {
        throw "USERPROFILE is not set. Pass -LocalCodexHome explicitly."
    }

    return [System.IO.Path]::GetFullPath(
        (Join-Path $env:USERPROFILE "Desktop\LOCAL-KD")
    )
}

function Get-DefaultLocalCodexSqliteHome {
    param(
        [string]$LocalCodexHome
    )

    if (-not [string]::IsNullOrWhiteSpace($env:CODEX_LOCAL_CODEX_SQLITE_HOME)) {
        return [System.IO.Path]::GetFullPath($env:CODEX_LOCAL_CODEX_SQLITE_HOME)
    }

    if ([string]::IsNullOrWhiteSpace($LocalCodexHome)) {
        throw "LocalCodexHome is not set. Pass -LocalCodexSqliteHome explicitly."
    }

    return [System.IO.Path]::GetFullPath((Join-Path $LocalCodexHome "sqlite"))
}

function Get-LocalPublishCommand {
    param([string]$Profile)

    if ($Profile -eq "release" -and $PublishForkFrontend) {
        return "just publish-local-codex-final -ForkRoot `"$ForkRoot`""
    }
    if ($Profile -eq "rebuild" -and $PublishForkFrontend) {
        return "just publish-local-codex-rebuild -ForkRoot `"$ForkRoot`""
    }

    $publisherPath = Join-Path $PSScriptRoot "publish-local-codex.ps1"
    $frontendArgs = if ($PublishForkFrontend) { " -PublishForkFrontend -ForkRoot `"$ForkRoot`"" } else { "" }
    if ($Profile -eq "pgo" -and -not [string]::IsNullOrWhiteSpace($PgoGenerateDirectory)) {
        return "powershell -NoProfile -ExecutionPolicy Bypass -File `"$publisherPath`" -Concise -NoSccache -BuildOnly -Profile $Profile -PgoGenerateDirectory `"$PgoGenerateDirectory`""
    }
    if ($Profile -eq "pgo") {
        return "powershell -NoProfile -ExecutionPolicy Bypass -File `"$publisherPath`" -Concise -SkipBuild -NoSccache -Profile $Profile -PgoProfileData `"$PgoProfileData`" -ConfigureDesktopLocalCli -RestartDesktopIfNeeded$frontendArgs"
    }
    return "powershell -NoProfile -ExecutionPolicy Bypass -File `"$publisherPath`" -Concise -Profile $Profile -ConfigureDesktopLocalCli -RestartDesktopIfNeeded$frontendArgs"
}

function Get-LocalPublishBuildTarget {
    param([string]$RepoRoot, [string]$Profile)

    if ($Profile -ne "pgo") {
        if ($null -eq $env:CARGO_BUILD_TARGET) {
            $cacheKey = "config-target:$RepoRoot"
            if (-not $script:LocalPublishBuildTargetCache.ContainsKey($cacheKey)) {
                $targets = [System.Collections.Generic.List[string]]::new()
                $configs = [ordered]@{}
                foreach ($path in (Get-LocalPublishCargoConfigPaths -CodexRs (Join-Path $RepoRoot "codex-rs"))) {
                    Add-LocalPublishCargoConfigFingerprint -Path $path -Configs $configs -Optional -VerifySelection -TargetSelection $targets
                }
                $script:LocalPublishBuildTargetCache[$cacheKey] = Resolve-PublishCargoConfigTarget -TargetSelection $targets
            }
            return $script:LocalPublishBuildTargetCache[$cacheKey]
        }
        if ($env:CARGO_BUILD_TARGET -cnotin @("x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc")) {
            throw "Unsupported Cargo publish target: $env:CARGO_BUILD_TARGET. Select a single Windows MSVC triple."
        }
        return $env:CARGO_BUILD_TARGET
    }
    if (-not $script:LocalPublishBuildTargetCache.ContainsKey($RepoRoot)) {
        Push-Location -LiteralPath (Join-Path $RepoRoot "codex-rs")
        try { $target = Get-WindowsRustyV8Target }
        finally { Pop-Location }
        if ([string]::IsNullOrWhiteSpace($target)) { throw "PGO requires a Windows MSVC Rust toolchain." }
        $script:LocalPublishBuildTargetCache[$RepoRoot] = $target
    }
    return $script:LocalPublishBuildTargetCache[$RepoRoot]
}

function Get-LocalPublishPgoConfiguration {
    param([string]$RepoRoot, [string]$Profile, [string]$GenerateDirectory, [string]$ProfileData)

    if ($Profile -ne "pgo") {
        if ($GenerateDirectory -or $ProfileData) { throw "PGO inputs require the pgo profile." }
        return $null
    }
    # Both passes must use the same Cargo profile settings, not ambient overrides.
    if (@(Get-ChildItem Env: | Where-Object { $_.Name -like "CARGO_PROFILE_*" -or $_.Name -eq "CARGO_INCREMENTAL" }).Count -gt 0) {
        throw "Unset CARGO_PROFILE_* and CARGO_INCREMENTAL overrides for PGO."
    }
    $target = Get-LocalPublishBuildTarget -RepoRoot $RepoRoot -Profile $Profile
    if (-not [string]::IsNullOrWhiteSpace($GenerateDirectory)) {
        if ($ProfileData) {
            throw "Instrumented PGO builds require only -PgoGenerateDirectory."
        }
        return [ordered]@{ mode = "generate"; target = $target; path = [IO.Path]::GetFullPath($GenerateDirectory); sha256 = $null }
    }
    if ([string]::IsNullOrWhiteSpace($ProfileData) -or $GenerateDirectory) {
        throw "Optimized PGO builds require only -PgoProfileData."
    }
    $path = [IO.Path]::GetFullPath($ProfileData)
    $hash = Get-CachedLocalPublishFileSha256 -Path $path -ForceRefresh
    if (-not (Test-Sha256Text -Value $hash)) { throw "PGO profile data is missing or unreadable: $path" }
    # Cargo fingerprints flags, not the contents of an external profile file.
    # Content-addressed filenames make every changed profile a new compiler input.
    if ([IO.Path]::GetFileName($path) -cne "profile-$hash.profdata") {
        throw "PGO profile data must be content-addressed as profile-<sha256>.profdata; rerun the PGO Optimize stage."
    }
    return [ordered]@{ mode = "use"; target = $target; path = $path; sha256 = $hash }
}

function Get-LocalPublishBuildName {
    param([string]$Profile)
    # Keep instrumentation artifacts and stamps separate without another profile.
    if ($Profile -eq "pgo" -and -not [string]::IsNullOrWhiteSpace($PgoGenerateDirectory)) {
        return "pgo-instrumented"
    }
    return $Profile
}

function Get-LocalPublishArtifactDirectory {
    param([string]$RepoRoot, [string]$Profile)

    $buildName = Get-LocalPublishBuildName -Profile $Profile
    $directory = Join-Path $RepoRoot "codex-rs\target\publish-$buildName"
    $target = Get-LocalPublishBuildTarget -RepoRoot $RepoRoot -Profile $Profile
    if ($target) { $directory = Join-Path $directory $target }
    $profileDir = if ($Profile -eq "dev") { "debug" } else { $Profile }
    return Join-Path $directory $profileDir
}

function Get-BuiltCodexPath {
    param(
        [string]$RepoRoot,
        [string]$Profile
    )

    return Join-Path (Get-LocalPublishArtifactDirectory -RepoRoot $RepoRoot -Profile $Profile) "codex.exe"
}

function Get-BuiltCodeModeHostPath {
    param(
        [string]$RepoRoot,
        [string]$Profile
    )

    return Join-Path (Get-LocalPublishArtifactDirectory -RepoRoot $RepoRoot -Profile $Profile) "codex-code-mode-host.exe"
}

function Get-BuiltRipgrepPath {
    param([string]$RepoRoot, [string]$Profile)
    return Join-Path (Get-LocalPublishArtifactDirectory -RepoRoot $RepoRoot -Profile $Profile) "codex-rg.exe"
}

function Get-FileLastWriteUtc {
    param(
        [string]$Path
    )

    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        return $null
    }

    return (Get-Item -LiteralPath $Path).LastWriteTimeUtc
}

function Format-UtcTimestamp {
    param(
        [AllowNull()]
        [object]$Value
    )

    if ($null -eq $Value) {
        return "<missing>"
    }

    return ([DateTime]$Value).ToString("o")
}


function Add-PublishProbeSupportType {
    if (([System.Management.Automation.PSTypeName]'CodexPublisher.BoundedProcess').Type) {
        return
    }

    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Collections;
using System.Collections.Generic;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using Microsoft.Win32.SafeHandles;

namespace CodexPublisher
{
    public sealed class UnconfirmedProbeCleanup : InvalidOperationException
    {
        public UnconfirmedProbeCleanup(string message) : base(message) { }
    }

    public static class BoundedProcess
    {
        // Assign the job at creation: no child can run (or survive interruption)
        // outside the job between CreateProcess and a later manual assignment.
        private const int JobList = 0x0002000D;
        private const int HandleList = 0x00020002;
        private const uint ExtendedStartupInfo = 0x00080000;
        private const uint NoWindow = 0x08000000;

        [StructLayout(LayoutKind.Sequential)]
        private struct SecurityAttributes
        {
            public int Length;
            public IntPtr SecurityDescriptor;
            public int InheritHandle;
        }

        [StructLayout(LayoutKind.Sequential)]
        private struct StartupInfo
        {
            public int Size;
            public IntPtr Reserved, Desktop, Title;
            public uint X, Y, XSize, YSize, XCountChars, YCountChars, FillAttribute, Flags;
            public ushort ShowWindow, ReservedSize;
            public IntPtr ReservedData, Stdin, Stdout, Stderr;
        }

        [StructLayout(LayoutKind.Sequential)]
        private struct StartupInfoEx
        {
            public StartupInfo Info;
            public IntPtr Attributes;
        }

        [StructLayout(LayoutKind.Sequential)]
        private struct ProcessInformation
        {
            public IntPtr Process, Thread;
            public uint ProcessId, ThreadId;
        }

        [StructLayout(LayoutKind.Sequential)]
        private struct BasicAccounting
        {
            public long TotalUserTime, TotalKernelTime, ThisPeriodTotalUserTime, ThisPeriodTotalKernelTime;
            public uint TotalPageFaultCount, TotalProcesses, ActiveProcesses, TotalTerminatedProcesses;
        }

        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern SafeFileHandle CreateJobObjectW(IntPtr attributes, IntPtr name);
        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool SetInformationJobObject(SafeFileHandle job, int infoClass, IntPtr info, uint length);
        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool QueryInformationJobObject(SafeFileHandle job, int infoClass, out BasicAccounting info, uint length, IntPtr returnLength);
        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool TerminateJobObject(SafeFileHandle job, uint exitCode);
        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool InitializeProcThreadAttributeList(IntPtr list, int count, int flags, ref IntPtr bytes);
        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool UpdateProcThreadAttribute(IntPtr list, uint flags, IntPtr attribute, IntPtr value, IntPtr size, IntPtr previous, IntPtr returnSize);
        [DllImport("kernel32.dll")]
        private static extern void DeleteProcThreadAttributeList(IntPtr list);
        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
        private static extern SafeFileHandle CreateFileW(string path, uint access, uint share, ref SecurityAttributes sa, uint creation, uint flags, IntPtr template);
        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
        private static extern bool CreateProcessW(string executable, StringBuilder commandLine, IntPtr processAttributes, IntPtr threadAttributes, bool inheritHandles, uint flags, IntPtr environment, string workingDirectory, ref StartupInfoEx startup, out ProcessInformation process);
        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool GetExitCodeProcess(SafeFileHandle process, out uint code);

        private static void Check(bool ok)
        {
            if (!ok) throw new Win32Exception(Marshal.GetLastWin32Error());
        }

        private static void CheckJobStatus(bool ok)
        {
            if (!ok)
                throw new UnconfirmedProbeCleanup("Could not confirm the Codex publisher probe job state: " + new Win32Exception(Marshal.GetLastWin32Error()).Message);
        }

        private static bool IsEmpty(SafeFileHandle job)
        {
            BasicAccounting info;
            CheckJobStatus(QueryInformationJobObject(job, 1, out info, (uint)Marshal.SizeOf(typeof(BasicAccounting)), IntPtr.Zero));
            return info.ActiveProcesses == 0;
        }

        private static void SetAttribute(IntPtr list, int attribute, IntPtr value, int size)
        {
            Check(UpdateProcThreadAttribute(list, 0, new IntPtr(attribute), value, new IntPtr(size), IntPtr.Zero, IntPtr.Zero));
        }

        private static string QuoteArgument(string argument)
        {
            // Windows argv rules include backslashes before quotes and before
            // the closing quote, e.g. for paths that end in a separator.
            var quoted = new StringBuilder("\"");
            int slashes = 0;
            foreach (char c in argument)
            {
                if (c == '\\') { ++slashes; continue; }
                quoted.Append('\\', c == '"' ? 2 * slashes + 1 : slashes);
                quoted.Append(c);
                slashes = 0;
            }
            return quoted.Append('\\', 2 * slashes).Append('"').ToString();
        }

        public static int Run(string executable, string[] arguments, string workingDirectory, string output, string error, IDictionary overrides, int timeoutMilliseconds)
        {
            var sa = new SecurityAttributes { Length = Marshal.SizeOf(typeof(SecurityAttributes)), InheritHandle = 1 };
            using (var job = CreateJobObjectW(IntPtr.Zero, IntPtr.Zero))
            using (var stdout = CreateFileW(output, 0x40000000, 1, ref sa, 5, 0x80, IntPtr.Zero))
            using (var stderr = CreateFileW(error, 0x40000000, 1, ref sa, 5, 0x80, IntPtr.Zero))
            using (var nul = CreateFileW("NUL", 0x80000000, 3, ref sa, 3, 0x80, IntPtr.Zero))
            {
                Check(!job.IsInvalid && !stdout.IsInvalid && !stderr.IsInvalid && !nul.IsInvalid);
                return RunInJob(job, stdout, stderr, nul, executable, arguments, workingDirectory, overrides, timeoutMilliseconds);
            }
        }

        private static int RunInJob(SafeFileHandle job, SafeFileHandle stdout, SafeFileHandle stderr, SafeFileHandle nul, string executable, string[] arguments, string workingDirectory, IDictionary overrides, int timeoutMilliseconds)
        {
            // JOBOBJECT_EXTENDED_LIMIT_INFORMATION. Keep all other limits unset.
            // A 64-bit OS can also run the 32-bit PowerShell host.
            int limitsSize = IntPtr.Size == 8 ? 144 : 112;
            var limits = new byte[limitsSize];
            limits[17] = 0x20; // BasicLimitInformation.LimitFlags = KILL_ON_JOB_CLOSE (0x2000).
            IntPtr bytes = IntPtr.Zero;
            InitializeProcThreadAttributeList(IntPtr.Zero, 2, 0, ref bytes);
            Check(bytes != IntPtr.Zero);
            IntPtr attributes = Marshal.AllocHGlobal(bytes);
            IntPtr handles = IntPtr.Zero;
            IntPtr jobHandle = IntPtr.Zero;
            IntPtr limitBuffer = IntPtr.Zero;
            IntPtr environment = IntPtr.Zero;
            bool initialized = false;
            try
            {
                limitBuffer = Marshal.AllocHGlobal(limitsSize);
                Marshal.Copy(limits, 0, limitBuffer, limitsSize);
                Check(SetInformationJobObject(job, 9, limitBuffer, (uint)limitsSize));
                Check(InitializeProcThreadAttributeList(attributes, 2, 0, ref bytes));
                initialized = true;
                handles = Marshal.AllocHGlobal(3 * IntPtr.Size);
                jobHandle = Marshal.AllocHGlobal(IntPtr.Size);
                Marshal.WriteIntPtr(handles, stdout.DangerousGetHandle());
                Marshal.WriteIntPtr(handles, IntPtr.Size, stderr.DangerousGetHandle());
                Marshal.WriteIntPtr(handles, 2 * IntPtr.Size, nul.DangerousGetHandle());
                Marshal.WriteIntPtr(jobHandle, job.DangerousGetHandle());
                SetAttribute(attributes, HandleList, handles, 3 * IntPtr.Size);
                SetAttribute(attributes, JobList, jobHandle, IntPtr.Size);

                var startup = new StartupInfoEx { Attributes = attributes };
                startup.Info.Size = Marshal.SizeOf(typeof(StartupInfoEx));
                startup.Info.Flags = 0x100; // STARTF_USESTDHANDLES.
                startup.Info.Stdin = nul.DangerousGetHandle();
                startup.Info.Stdout = stdout.DangerousGetHandle();
                startup.Info.Stderr = stderr.DangerousGetHandle();
                var command = new StringBuilder(QuoteArgument(executable));
                foreach (string argument in arguments) command.Append(' ').Append(QuoteArgument(argument));

                if (overrides != null && overrides.Count > 0)
                {
                    var variables = new SortedDictionary<string, string>(StringComparer.OrdinalIgnoreCase);
                    foreach (DictionaryEntry entry in Environment.GetEnvironmentVariables())
                        variables[(string)entry.Key] = (string)entry.Value;
                    foreach (DictionaryEntry entry in overrides)
                        variables[(string)entry.Key] = (string)entry.Value;
                    var block = new StringBuilder();
                    foreach (var entry in variables)
                        block.Append(entry.Key).Append('=').Append(entry.Value).Append('\0');
                    block.Append('\0');
                    environment = Marshal.StringToHGlobalUni(block.ToString());
                }
                ProcessInformation child;
                var timer = Stopwatch.StartNew();
                Check(CreateProcessW(executable, command, IntPtr.Zero, IntPtr.Zero, true, ExtendedStartupInfo | NoWindow | 0x400, environment, workingDirectory, ref startup, out child));
                using (var process = new SafeFileHandle(child.Process, true))
                using (var thread = new SafeFileHandle(child.Thread, true))
                {
                    do
                    {
                        if (IsEmpty(job))
                        {
                            uint code;
                            Check(GetExitCodeProcess(process, out code));
                            return unchecked((int)code);
                        }
                        Thread.Sleep(20);
                    } while (timer.ElapsedMilliseconds < timeoutMilliseconds);

                    CheckJobStatus(TerminateJobObject(job, 1));
                    timer.Restart();
                    while (!IsEmpty(job))
                    {
                        if (timer.ElapsedMilliseconds >= 5000)
                            throw new UnconfirmedProbeCleanup("Could not confirm termination of the Codex publisher probe tree: " + executable);
                        Thread.Sleep(20);
                    }
                    throw new TimeoutException("Codex publisher probe exceeded " + timeoutMilliseconds + " ms: " + executable);
                }
            }
            finally
            {
                if (initialized) DeleteProcThreadAttributeList(attributes);
                Marshal.FreeHGlobal(attributes);
                Marshal.FreeHGlobal(handles);
                Marshal.FreeHGlobal(jobHandle);
                Marshal.FreeHGlobal(limitBuffer);
                Marshal.FreeHGlobal(environment);
            }
        }
    }
}
'@
}

function Invoke-CodexPublishProbe {
    param([string]$Executable, [string[]]$Arguments, [string]$WorkingDirectory,
        [int]$TimeoutMilliseconds = 30000, [hashtable]$EnvironmentOverrides)

    Add-PublishProbeSupportType
    if (-not $WorkingDirectory) { $WorkingDirectory = $ExecutionContext.SessionState.Path.CurrentFileSystemLocation.ProviderPath }
    $stdoutPath = $null
    $stderrPath = $null
    try {
        $stdoutPath = [IO.Path]::GetTempFileName()
        $stderrPath = [IO.Path]::GetTempFileName()
        # Separate file handles let the child write either stream without
        # blocking on pipe capacity. Wait for the whole owned job, not parent exit.
        $code = [CodexPublisher.BoundedProcess]::Run($Executable, $Arguments, $WorkingDirectory,
            $stdoutPath, $stderrPath, $EnvironmentOverrides, $TimeoutMilliseconds)
        $encoding = [Text.UTF8Encoding]::new($false)
        $errorText = [IO.File]::OpenRead($stderrPath)
        try {
            if ($errorText.Length -gt 8192) { $errorText.Position = $errorText.Length - 8192 }
            $reader = [IO.StreamReader]::new($errorText, $encoding)
            try { $stderr = $reader.ReadToEnd() }
            finally { $reader.Dispose() }
        }
        finally { $errorText.Dispose() }
        return [pscustomobject]@{ ExitCode = $code; Stdout = [IO.File]::ReadAllText($stdoutPath, $encoding); Stderr = $stderr }
    }
    finally {
        foreach ($path in @($stdoutPath, $stderrPath)) {
            if ($path) {
                # Windows can still be releasing inherited output handles after job exit.
                # Retry only sharing/lock violations, without masking the probe result.
                for ($attempt = 0; ; $attempt++) {
                    try {
                        [IO.File]::Delete($path)
                        break
                    }
                    catch {
                        $cause = $_.Exception.GetBaseException()
                        if ($attempt -ge 10 -or $cause -isnot [IO.IOException] -or
                            ($cause.HResult -band 0xffff) -notin @(32, 33)) {
                            Write-Warning "Could not remove probe output $path : $($cause.Message)"
                            break
                        }
                        Start-Sleep -Milliseconds 100
                    }
                }
            }
        }
    }
}

function Invoke-GitNulDelimitedList {
    param(
        [string]$GitPath,
        [string]$RepoRoot,
        [string[]]$Arguments
    )

    foreach ($argument in $Arguments) {
        if ($argument -match '[\s"]') {
            throw "Invoke-GitNulDelimitedList only accepts fixed, whitespace-free Git arguments."
        }
    }

    $result = Invoke-CodexPublishProbe -Executable $GitPath -Arguments $Arguments -WorkingDirectory $RepoRoot -TimeoutMilliseconds 60000
    return [pscustomobject]@{
        ExitCode = $result.ExitCode
        Records = @($result.Stdout.Split([char]0) | Where-Object { $_.Length -gt 0 })
        Error = $result.Stderr.Trim()
    }
}

function Get-SourceNewestWriteUtcForProof {
    param(
        [AllowNull()]
        [object]$SourceSnapshot,
        [string]$StampPath
    )

    if ($null -ne $SourceSnapshot -and $null -ne $SourceSnapshot.NewestWriteUtc) {
        return $SourceSnapshot.NewestWriteUtc
    }

    return Get-BuildStampNewestWriteUtc -StampPath $StampPath
}

function Get-CachedLocalPublishFileSha256 {
    param(
        [string]$Path,
        [switch]$ForceRefresh
    )

    $fullPath = [System.IO.Path]::GetFullPath($Path)
    $before = [System.IO.FileInfo]::new($fullPath)
    $before.Refresh()
    if (-not $before.Exists) {
        return "<missing>"
    }

    try {
        $cacheEntry = $script:LocalPublishContentHashCache[$fullPath]
        if (
            -not $ForceRefresh -and
            $null -ne $cacheEntry -and
            $cacheEntry.Length -eq $before.Length -and
            $cacheEntry.LastWriteTimeUtcTicks -eq $before.LastWriteTimeUtc.Ticks
        ) {
            return $cacheEntry.Sha256
        }

        $observation = Get-VerifiedFileHashObservation `
            -Path $fullPath `
            -Before $before
        if ($null -eq $observation -or
            -not (Test-Sha256Text -Value $observation.Sha256)) {
            return $null
        }

        $script:LocalPublishContentHashCache[$fullPath] = $observation
        return $observation.Sha256
    }
    catch {
        return $null
    }
}

function Get-LocalPublishBuildInputSnapshot {
    param(
        [string]$RepoRoot
    )

    $git = Get-Command git -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $git) {
        return $null
    }

    $oldErrorActionPreference = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        $inputPathsResult = Invoke-GitNulDelimitedList `
            -GitPath $git.Source `
            -RepoRoot $RepoRoot `
            -Arguments (@("-c", "core.quotepath=false", "ls-files", "-z", "--cached", "--others", "--exclude-standard", "--") + $script:LocalPublishBuildInputPathspec)
        $inputPaths = @($inputPathsResult.Records)
        $inputPathsExitCode = $inputPathsResult.ExitCode
        $head = Invoke-CodexPublishProbe -Executable $git.Source -WorkingDirectory $RepoRoot -Arguments @("rev-parse", "--verify", "HEAD")
        $headCommit = @($head.Stdout.Trim() -split "\r?\n")
        $headCommitExitCode = $head.ExitCode
    }
    finally {
        $ErrorActionPreference = $oldErrorActionPreference
    }
    if (
        $inputPathsExitCode -ne 0 -or
        $headCommitExitCode -ne 0 -or
        $headCommit.Count -ne 1 -or
        [string]::IsNullOrWhiteSpace([string]$headCommit[0])
    ) {
        return $null
    }

    $relevantPaths = [System.Collections.Generic.List[string]]::new()
    foreach ($inputPath in $inputPaths) {
        $relevantPaths.Add(([string]$inputPath -replace "\\", "/"))
    }

    # skills/build.rs stages the filesystem, not the Git index. Bind ignored
    # files and directory names (including empty directories) to the skip key.
    # Keep the file-only receipt separate from these directory records.
    $skillDirectories = [Collections.Generic.List[string]]::new()
    $skillRoot = "codex-rs/skills/src/assets/samples"
    try {
        $ancestor = $RepoRoot
        foreach ($part in $skillRoot.Split('/')) {
            $ancestor = [IO.Path]::Combine($ancestor, $part)
            if ([IO.File]::GetAttributes($ancestor) -band [IO.FileAttributes]::ReparsePoint) { return $null }
        }
        $pending = [Collections.Generic.Stack[string]]::new()
        $pending.Push($skillRoot)
        while ($pending.Count) {
            $relative = $pending.Pop()
            $skillDirectories.Add($relative)
            $directory = [IO.DirectoryInfo]::new([IO.Path]::Combine($RepoRoot, $relative))
            foreach ($entry in $directory.EnumerateFileSystemInfos()) {
                if ($entry -is [IO.DirectoryInfo] -and $entry.Name -ceq "__pycache__") { continue }
                if ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) { return $null }
                $child = "$relative/$($entry.Name)"
                if ($entry -is [IO.DirectoryInfo]) { $pending.Push($child) }
                else { $relevantPaths.Add($child) }
            }
        }
    }
    catch {
        Write-Verbose "Bundled skill inventory unavailable: $($_.Exception.Message)"
        return $null
    }
    $skillDirectories.Sort([StringComparer]::Ordinal)
    [string[]]$sortedPaths = @($relevantPaths.ToArray())
    [Array]::Sort($sortedPaths, [StringComparer]::Ordinal)

    $sha256 = [Security.Cryptography.SHA256]::Create()
    $utf8 = [Text.UTF8Encoding]::new($false)
    $empty = [byte[]]::new(0)
    $newestWriteUtc = $null
    $sourceFiles = [ordered]@{}
    [long]$sourceBytes = 0
    try {
        $recipeFingerprint = Get-LocalPublishBuildRecipeFingerprint -RepoRoot $RepoRoot
        $prefixBytes = $utf8.GetBytes("codex-local-publish-inputs-v7`nhead=$(([string]$headCommit[0]).Trim())`nrecipe=$recipeFingerprint`n")
        [void]$sha256.TransformBlock($prefixBytes, 0, $prefixBytes.Length, $prefixBytes, 0)
        foreach ($directory in $skillDirectories) {
            $bytes = $utf8.GetBytes("dir:$($utf8.GetByteCount($directory)):$directory`n")
            [void]$sha256.TransformBlock($bytes, 0, $bytes.Length, $bytes, 0)
        }
        $previousPath = $null
        foreach ($normalized in $sortedPaths) {
            if ($normalized -ceq $previousPath) {
                continue
            }
            $previousPath = $normalized
            $pathBytes = $utf8.GetBytes($normalized)
            $path = [IO.Path]::Combine($RepoRoot, ($normalized -replace "/", [IO.Path]::DirectorySeparatorChar))
            $fileInfo = [System.IO.FileInfo]::new($path)
            if (-not $fileInfo.Exists) {
                # A Gitlink is not a deleted file; the parent index cannot
                # establish what is in that worktree.
                if ([IO.Directory]::Exists($path)) { return $null }
                $missingBytes = $utf8.GetBytes("missing:$($pathBytes.Length):$normalized`n")
                [void]$sha256.TransformBlock($missingBytes, 0, $missingBytes.Length, $missingBytes, 0)
                $deletedWriteUtc = [DateTime]::UtcNow
                if ($null -eq $newestWriteUtc -or $deletedWriteUtc -gt $newestWriteUtc) {
                    $newestWriteUtc = $deletedWriteUtc
                }
                continue
            }

            if ($null -eq $newestWriteUtc -or $fileInfo.LastWriteTimeUtc -gt $newestWriteUtc) {
                $newestWriteUtc = $fileInfo.LastWriteTimeUtc
            }
            $fileSha256 = Get-CachedLocalPublishFileSha256 -Path $path -ForceRefresh
            if (-not (Test-Sha256Text -Value $fileSha256)) {
                return $null
            }
            $sourceFiles[$normalized] = $fileSha256
            $sourceBytes += $fileInfo.Length
            $headerBytes = $utf8.GetBytes(
                "file:$($pathBytes.Length):${normalized}:$($fileInfo.Length):$fileSha256`n"
            )
            [void]$sha256.TransformBlock($headerBytes, 0, $headerBytes.Length, $headerBytes, 0)
        }

        [void]$sha256.TransformFinalBlock($empty, 0, 0)
        return [pscustomobject]@{
            Fingerprint = [BitConverter]::ToString($sha256.Hash).Replace("-", "").ToLowerInvariant()
            NewestWriteUtc = $newestWriteUtc
            SourceFiles = $sourceFiles
            SourceBytes = $sourceBytes
            Head = ([string]$headCommit[0]).Trim()
        }
    }
    catch {
        if ($_.Exception.GetBaseException().GetType().FullName -eq "CodexPublisher.UnconfirmedProbeCleanup") { throw }
        Write-Verbose "Publish input snapshot unavailable: $($_.Exception.Message)"
        return $null
    }
    finally {
        $sha256.Dispose()
    }
}

function Test-Sha256Text {
    param(
        [AllowNull()]
        [object]$Value
    )

    return $null -ne $Value -and ([string]$Value) -cmatch "\A[0-9a-f]{64}\z"
}

function Read-BuildStamp {
    param(
        [string]$StampPath
    )

    if (-not (Test-Path -LiteralPath $StampPath -PathType Leaf)) {
        return $null
    }

    try {
        $stamp = [IO.File]::ReadAllText($StampPath) | ConvertFrom-Json
        $schemaVersion = $stamp.PSObject.Properties["schemaVersion"]
        $profile = $stamp.PSObject.Properties["profile"]
        $sourceFingerprint = $stamp.PSObject.Properties["sourceFingerprint"]
        $sourceNewestWriteUtc = $stamp.PSObject.Properties["sourceNewestWriteUtc"]
        $codexSha256 = $stamp.PSObject.Properties["codexSha256"]
        $codeModeHostSha256 = $stamp.PSObject.Properties["codeModeHostSha256"]
        $ripgrepSha256 = $stamp.PSObject.Properties["ripgrepSha256"]
        $writtenAtUtc = $stamp.PSObject.Properties["writtenAtUtc"]
        $receiptSha256 = $stamp.PSObject.Properties["buildReceiptSha256"]
        if (
            $null -eq $schemaVersion -or [string]$schemaVersion.Value -cne "5" -or
            $null -eq $profile -or [string]::IsNullOrWhiteSpace([string]$profile.Value) -or
            $null -eq $sourceFingerprint -or -not (Test-Sha256Text -Value $sourceFingerprint.Value) -or
            $null -eq $codexSha256 -or -not (Test-Sha256Text -Value $codexSha256.Value) -or
            $null -eq $codeModeHostSha256 -or -not (Test-Sha256Text -Value $codeModeHostSha256.Value) -or
            $null -eq $ripgrepSha256 -or -not (Test-Sha256Text -Value $ripgrepSha256.Value) -or
            $null -eq $receiptSha256 -or -not (Test-Sha256Text -Value $receiptSha256.Value) -or
            $null -eq $writtenAtUtc -or [string]::IsNullOrWhiteSpace([string]$writtenAtUtc.Value)
        ) {
            return $null
        }

        # PowerShell 7 eagerly decodes JSON timestamps as DateTime, whereas
        # Windows PowerShell leaves strings. Preserve the round-trip text for
        # both validation here and the timestamp consumers below.
        foreach ($property in @($writtenAtUtc, $sourceNewestWriteUtc)) {
            if ($null -ne $property -and $property.Value -is [DateTime]) {
                $property.Value = $property.Value.ToString("o", [Globalization.CultureInfo]::InvariantCulture)
            }
        }
        [void][DateTime]::ParseExact(
            [string]$writtenAtUtc.Value,
            "o",
            [Globalization.CultureInfo]::InvariantCulture,
            [Globalization.DateTimeStyles]::RoundtripKind
        )
        if ($null -ne $sourceNewestWriteUtc -and $null -ne $sourceNewestWriteUtc.Value) {
            [void][DateTime]::ParseExact(
                [string]$sourceNewestWriteUtc.Value,
                "o",
                [Globalization.CultureInfo]::InvariantCulture,
                [Globalization.DateTimeStyles]::RoundtripKind
            )
        }

        return [pscustomobject]@{
            Profile = [string]$profile.Value
            SourceFingerprint = ([string]$sourceFingerprint.Value).ToLowerInvariant()
            SourceNewestWriteUtc = if ($null -eq $sourceNewestWriteUtc) { $null } else { $sourceNewestWriteUtc.Value }
            CodexSha256 = ([string]$codexSha256.Value).ToLowerInvariant()
            CodeModeHostSha256 = ([string]$codeModeHostSha256.Value).ToLowerInvariant()
            RipgrepSha256 = [string]$ripgrepSha256.Value
            BuildReceiptSha256 = if ($null -ne $receiptSha256) { ([string]$receiptSha256.Value).ToLowerInvariant() }
        }
    }
    catch {
        return $null
    }
}

function Get-AutoSkipBuildDecision {
    param(
        [string]$RepoRoot,
        [string]$StampPath,
        [string]$Profile,
        [string]$SourceExe,
        [string]$SourceCodeModeHostExe,
        [AllowNull()]
        [object]$SourceSnapshot
    )
    $sourceRipgrepExe = Get-BuiltRipgrepPath -RepoRoot $RepoRoot -Profile $Profile

    if (
        -not (Test-Path -LiteralPath $SourceExe -PathType Leaf) -or
        -not (Test-Path -LiteralPath $sourceRipgrepExe -PathType Leaf) -or
        -not (Test-Path -LiteralPath $SourceCodeModeHostExe -PathType Leaf)
    ) {
        return [pscustomobject]@{ CanSkip = $false; Reason = "source artifact missing"; SourceSnapshot = $null; StampedArtifactsCurrent = $false }
    }

    $stamp = Read-BuildStamp -StampPath $StampPath
    if ($null -eq $stamp) {
        $reason = if (Test-Path -LiteralPath $StampPath -PathType Leaf) {
            "build stamp legacy or invalid"
        }
        else {
            "build stamp missing"
        }
        return [pscustomobject]@{ CanSkip = $false; Reason = $reason; SourceSnapshot = $null; StampedArtifactsCurrent = $false }
    }
    if ($stamp.Profile -cne $Profile) {
        return [pscustomobject]@{ CanSkip = $false; Reason = "build stamp profile mismatch"; SourceSnapshot = $null; StampedArtifactsCurrent = $false }
    }

    if ($null -eq $SourceSnapshot) {
        $SourceSnapshot = Get-LocalPublishBuildInputSnapshot -RepoRoot $RepoRoot
    }
    $sourceFingerprint = if ($null -eq $SourceSnapshot) {
        $null
    }
    else {
        $SourceSnapshot.Fingerprint
    }
    if (-not (Test-Sha256Text -Value $sourceFingerprint)) {
        return [pscustomobject]@{ CanSkip = $false; Reason = "publish input fingerprint unavailable"; SourceSnapshot = $null; StampedArtifactsCurrent = $false }
    }

    # Compare artifacts even when inputs changed: artifacts that still equal the
    # stamp are provably the build of the stamped inputs, not merely old files.
    $stampedArtifactsCurrent = (
        $stamp.CodexSha256 -ceq (Get-CachedLocalPublishFileSha256 -Path $SourceExe) -and
        $stamp.RipgrepSha256 -ceq (Get-CachedLocalPublishFileSha256 -Path $sourceRipgrepExe) -and
        $stamp.CodeModeHostSha256 -ceq (Get-CachedLocalPublishFileSha256 -Path $SourceCodeModeHostExe)
    )
    if ($stamp.SourceFingerprint -cne $sourceFingerprint) {
        return [pscustomobject]@{ CanSkip = $false; Reason = "tracked publish inputs changed"; SourceSnapshot = $SourceSnapshot; StampedArtifactsCurrent = $stampedArtifactsCurrent }
    }
    if (-not $stampedArtifactsCurrent) {
        return [pscustomobject]@{ CanSkip = $false; Reason = "source artifact differs from stamped build"; SourceSnapshot = $SourceSnapshot; StampedArtifactsCurrent = $false }
    }

    $buildReceipt = $null
    if ($stamp.BuildReceiptSha256) {
        try {
            $buildReceipt = Resolve-ManifestBuildReceipt -Entry ([pscustomobject]@{
                Path = Join-Path (Split-Path -Parent $SourceExe) "build-receipt.json"
                Sha256 = $stamp.BuildReceiptSha256
            }) -RoleDigests @{
                "entrypoint" = $stamp.CodexSha256; "code-mode-host" = $stamp.CodeModeHostSha256
                "ripgrep" = $stamp.RipgrepSha256
            } -RoleSizes @{
                "entrypoint" = [IO.FileInfo]::new($SourceExe).Length
                "code-mode-host" = [IO.FileInfo]::new($SourceCodeModeHostExe).Length
                "ripgrep" = [IO.FileInfo]::new($sourceRipgrepExe).Length
            }
        }
        catch {
            return [pscustomobject]@{ CanSkip = $false; Reason = "build receipt invalid: $($_.Exception.Message)"; SourceSnapshot = $SourceSnapshot; StampedArtifactsCurrent = $true }
        }
    }
    return [pscustomobject]@{
        CanSkip = $true
        Reason = "source artifacts and tracked publish inputs match build stamp"
        SourceSnapshot = $SourceSnapshot
        StampedArtifactsCurrent = $true
        BuildReceipt = $buildReceipt
        CodexSha256 = $stamp.CodexSha256
        CodeModeHostSha256 = $stamp.CodeModeHostSha256
        RipgrepSha256 = $stamp.RipgrepSha256
    }
}

function Get-BuildStampPath {
    param(
        [string]$RepoRoot,
        [string]$Profile
    )

    $buildName = Get-LocalPublishBuildName -Profile $Profile
    return Join-Path $RepoRoot (Join-Path "codex-rs\target" "codex-local-publish-$buildName.stamp")
}

function Get-BuildStampNewestWriteUtc {
    param(
        [string]$StampPath
    )

    $stamp = Read-BuildStamp -StampPath $StampPath
    if ($null -eq $stamp -or $null -eq $stamp.SourceNewestWriteUtc) {
        return $null
    }

    try {
        return [DateTime]::ParseExact(
            [string]$stamp.SourceNewestWriteUtc,
            "o",
            [Globalization.CultureInfo]::InvariantCulture,
            [Globalization.DateTimeStyles]::RoundtripKind
        )
    }
    catch {
        return $null
    }
}

function Write-LocalPublishBuildReceipt {
    param([string]$RepoRoot, [object]$Snapshot, [hashtable]$Build, [string]$SourceExe, [string]$SourceCodeModeHostExe)

    $binaries = @(
        foreach ($path in @($SourceExe, $SourceCodeModeHostExe, $Build.Context.ripgrep.installedPath)) {
            $before = [IO.FileInfo]::new($path)
            if (-not $before.Exists) { throw "Cannot bind absent Cargo artifact: $path" }
            $file = Get-VerifiedFileHashObservation -Path $path -Before $before
            if ($null -eq $file) { throw "Cargo artifact changed while recording the build receipt: $path" }
            [ordered]@{ name = $before.Name; bytes = $file.Length; sha256 = $file.Sha256; cargoPath = $path }
        }
    )
    if ($binaries[2].sha256 -cne $Build.Context.environment.KD4_BUNDLED_RG_SHA256) {
        throw "Search helper changed after binding it to the KD4 build."
    }
    # The managed build receipt's manifest identity is the ordered path/NUL/hash
    # inventory, separate from the publisher's source-and-recipe skip key.
    $manifest = [Text.StringBuilder]::new()
    foreach ($name in $Snapshot.SourceFiles.Keys) {
        [void]$manifest.Append($name).Append([char]0).Append($Snapshot.SourceFiles[$name]).Append([char]10)
    }
    $receipt = [ordered]@{
        version = 1
        createdUtc = [DateTime]::UtcNow.ToString("o")
        producer = "kd4-local-publisher"
        exitCode = 0
        command = $Build.Command
        sourceRoot = $RepoRoot
        buildRoot = $RepoRoot
        sourceRevision = $Snapshot.Head
        sourceManifest = [ordered]@{
            sha256 = Get-TextSha256 -Value $manifest.ToString()
            files = $Snapshot.SourceFiles.Count
            bytes = $Snapshot.SourceBytes
        }
        sourceFiles = $Snapshot.SourceFiles
        sourceClosure = @{ reusable = $false; gaps = @("Local publisher input inventory is not a managed frozen-build closure.") }
        buildContext = $Build.Context
        resolvedCompileSettings = $Build.Artifacts
        rustc = $Build.Rustc
        targetDir = $Build.TargetDir
        binaries = $binaries
    }
    $path = Join-Path (Split-Path -Parent $SourceExe) "build-receipt.json"
    $temp = "$path.$([Guid]::NewGuid().ToString('N')).tmp"
    try {
        [IO.File]::WriteAllText($temp, ($receipt | ConvertTo-Json -Depth 20 -Compress), [Text.UTF8Encoding]::new($false))
        $hash = Get-FileSha256 -Path $temp
        $null = Resolve-ManifestBuildReceipt -Entry @{ Path = $temp; Sha256 = $hash } -RoleDigests @{
            "entrypoint" = $binaries[0].sha256; "code-mode-host" = $binaries[1].sha256
            "ripgrep" = $binaries[2].sha256
        } -RoleSizes @{ "entrypoint" = $binaries[0].bytes; "code-mode-host" = $binaries[1].bytes; "ripgrep" = $binaries[2].bytes }
        [IO.File]::Move($temp, $path)
        return [pscustomobject]@{ Path = $path; Sha256 = $hash; Binaries = $binaries }
    }
    finally {
        if ([IO.File]::Exists($temp)) { [IO.File]::Delete($temp) }
    }
}

function Write-BuildStamp {
    param(
        [string]$StampPath,
        [string]$Profile,
        [string]$SourceFingerprint,
        [object]$BuildReceipt,
        [AllowNull()]
        [object]$SourceNewestUtc
    )

    if (-not (Test-Sha256Text -Value $SourceFingerprint)) {
        throw "Cannot write local publish build stamp without a valid source fingerprint."
    }

    $parent = Split-Path -Parent $StampPath
    New-Item -ItemType Directory -Path $parent -Force | Out-Null
    $stamp = [ordered]@{
        schemaVersion = 5
        profile = $Profile
        sourceFingerprint = $SourceFingerprint
        sourceNewestWriteUtc = if ($null -eq $SourceNewestUtc) { $null } else { ([DateTime]$SourceNewestUtc).ToString("o") }
        codexSha256 = $BuildReceipt.Binaries[0].sha256
        codeModeHostSha256 = $BuildReceipt.Binaries[1].sha256
        ripgrepSha256 = $BuildReceipt.Binaries[2].sha256
        buildReceiptSha256 = $BuildReceipt.Sha256
        writtenAtUtc = [DateTime]::UtcNow.ToString("o")
    }
    $temporaryPath = "$StampPath.$([Guid]::NewGuid().ToString('N')).tmp"
    try {
        $utf8WithoutBom = [Text.UTF8Encoding]::new($false)
        [IO.File]::WriteAllText($temporaryPath, ($stamp | ConvertTo-Json -Compress), $utf8WithoutBom)
        if (Test-Path -LiteralPath $StampPath -PathType Leaf) {
            [IO.File]::Replace($temporaryPath, $StampPath, [System.Management.Automation.Language.NullString]::Value)
        }
        else {
            [IO.File]::Move($temporaryPath, $StampPath)
        }
    }
    finally {
        if (Test-Path -LiteralPath $temporaryPath -PathType Leaf) {
            Remove-Item -LiteralPath $temporaryPath -Force
        }
    }
}

function Remove-BuildStamp {
    param(
        [string]$StampPath
    )

    if (Test-Path -LiteralPath $StampPath -PathType Leaf) {
        Remove-Item -LiteralPath $StampPath -Force
    }
}

function Test-FileStaleAgainstSource {
    param(
        [AllowNull()]
        [object]$SourceNewestUtc,
        [AllowNull()]
        [object]$FileLastWriteUtc
    )

    if ($null -eq $SourceNewestUtc -or $null -eq $FileLastWriteUtc) {
        return $true
    }

    try {
        return ([DateTime]$SourceNewestUtc) -gt ([DateTime]$FileLastWriteUtc).AddSeconds(1)
    }
    catch {
        # Unknown or malformed timestamp evidence must never prove an artifact fresh.
        return $true
    }
}

function Get-VersionProofLines {
    param(
        [string]$Path,
        [int]$TimeoutMilliseconds = 2000,
        [int]$Attempts = 1
    )

    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        return @("<missing>")
    }

    $attemptCount = [Math]::Max(1, $Attempts)
    for ($attempt = 1; $attempt -le $attemptCount; $attempt += 1) {
        try {
            $result = Invoke-CodexPublishProbe -Executable $Path -Arguments @("--version") -TimeoutMilliseconds $TimeoutMilliseconds
            $exitCode = $result.ExitCode
            $output = @($result.Stdout, $result.Stderr)
            $lines = @($output -split "\r?\n" | Where-Object {
                    -not [string]::IsNullOrWhiteSpace([string]$_)
                } | ForEach-Object { [string]$_ })

            if ($exitCode -eq 0 -and $lines.Count -gt 0) {
                return $lines
            }

            if ($lines.Count -gt 0) {
                return @("<unavailable: exit ${exitCode}: $($lines[0])>")
            }

            return @("<unavailable: exit $exitCode>")
        }
        catch {
            $cause = $_.Exception.GetBaseException()
            if ($cause.GetType().FullName -eq "CodexPublisher.UnconfirmedProbeCleanup") { throw }
            if ($cause -is [TimeoutException] -and $attempt -lt $attemptCount) {
                Start-Sleep -Milliseconds 250
                continue
            }
            return @("<unavailable: $($cause.Message)>")
        }
    }
}

function Get-VersionDetail {
    param(
        [string[]]$VersionLines,
        [string]$Name
    )

    foreach ($line in $VersionLines) {
        if ($line -match "^\s*$([regex]::Escape($Name))\s*:\s*(.+?)\s*$") {
            return $Matches[1]
        }
    }

    return "<missing>"
}

function Test-VersionProofAvailable {
    param(
        [string[]]$VersionLines
    )

    if ($VersionLines.Count -eq 0) {
        return $false
    }

    return $VersionLines[0] -cmatch '^codex(?:-cli)?\s+\S+\s*$'
}

function Write-VersionProofLinesBlock {
    param(
        [string]$Prefix,
        [string[]]$VersionLines
    )

    Write-ProofLine "$($Prefix)Version" $VersionLines[0]
    Write-ProofLine "$($Prefix)Commit" (Get-VersionDetail -VersionLines $VersionLines -Name "commit")
    Write-ProofLine "$($Prefix)Dirty" (Get-VersionDetail -VersionLines $VersionLines -Name "dirty")
    Write-ProofLine "$($Prefix)Profile" (Get-VersionDetail -VersionLines $VersionLines -Name "profile")
    Write-ProofLine "$($Prefix)Built" (Get-VersionDetail -VersionLines $VersionLines -Name "built")
}

function Assert-SourceBundleVersion {
    param(
        [string[]]$VersionLines,
        [string]$ExpectedVersion
    )

    if (-not (Test-VersionProofAvailable -VersionLines $VersionLines)) {
        throw "Source bundle executable failed --version verification."
    }
    $versionMatch = [regex]::Match($VersionLines[0], '^codex(?:-cli)?\s+(\S+)\s*$')
    if (-not $versionMatch.Success -or $versionMatch.Groups[1].Value -cne $ExpectedVersion) {
        throw "Source bundle version mismatch: expected $ExpectedVersion, got '$($VersionLines[0])'."
    }
}

function Write-VersionProofBlock {
    param(
        [string]$Prefix,
        [string]$Path
    )

    $versionLines = @(Get-VersionProofLines -Path $Path)
    Write-VersionProofLinesBlock -Prefix $Prefix -VersionLines $versionLines
}

# Desktop routing, process, and environment helpers.

function Get-RunningCodexTargetProcesses {
    param(
        [string]$TargetPath
    )

    $targetFullPath = [System.IO.Path]::GetFullPath($TargetPath)
    $processName = [System.IO.Path]::GetFileNameWithoutExtension($targetFullPath)
    try {
        $candidates = @(Get-Process -Name $processName -ErrorAction SilentlyContinue)
    }
    catch {
        $script:RunningTargetProcessProbeError = $_.Exception.Message
        return @()
    }

    return @(
        foreach ($process in $candidates) {
            try {
                $processPath = $process.Path
                $processStartTimeUtcTicks = $process.StartTime.ToUniversalTime().Ticks
            }
            catch {
                if (
                    $null -eq (
                        Get-Variable `
                            -Name RunningTargetProcessProbeWarnings `
                            -Scope Script `
                            -ErrorAction SilentlyContinue
                    )
                ) {
                    $script:RunningTargetProcessProbeWarnings = [System.Collections.Generic.List[string]]::new()
                }
                $script:RunningTargetProcessProbeWarnings.Add(
                    "pid=$($process.Id): $($_.Exception.Message)"
                )
                continue
            }

            if (
                -not [string]::IsNullOrWhiteSpace($processPath) -and
                [string]::Equals(
                    [System.IO.Path]::GetFullPath($processPath),
                    $targetFullPath,
                    [System.StringComparison]::OrdinalIgnoreCase
                )
            ) {
                [pscustomobject]@{
                    Id = $process.Id
                    Path = $processPath
                    StartTimeUtcTicks = $processStartTimeUtcTicks
                }
            }
        }
    )
}

function Get-RunningCodexBundleProcesses {
    param([string[]]$BundlePaths)

    $processes = @(
        foreach ($path in $BundlePaths) {
            Get-RunningCodexTargetProcesses -TargetPath $path
        }
    )
    return @($processes | Sort-Object -Property Id -Unique)
}

function Get-CodexTurnHostProcess {
    param(
        [string[]]$BundlePaths
    )

    # Commands started by a Codex agent turn inherit CODEX_THREAD_ID. When an
    # ancestor is a bundle binary or Desktop, replacing or restarting it ends
    # that turn before it can verify or report the publish.
    if ([string]::IsNullOrWhiteSpace($env:CODEX_THREAD_ID)) {
        return $null
    }
    $hostFullPaths = @(
        foreach ($hostPath in @($BundlePaths) + @(Get-CodexDesktopExecutableProof)) {
            if (-not [string]::IsNullOrWhiteSpace($hostPath) -and -not $hostPath.StartsWith("<")) {
                [System.IO.Path]::GetFullPath($hostPath)
            }
        }
    )
    $processesById = @{}
    try {
        foreach ($process in @(Get-CimInstance Win32_Process -Property ProcessId, ParentProcessId, ExecutablePath -ErrorAction Stop)) {
            $processesById[[int]$process.ProcessId] = $process
        }
    }
    catch {
        # Fail closed: an unverifiable ancestry must not stop a possible host.
        return [pscustomobject]@{ Id = "<unknown>"; Path = "<unavailable: $($_.Exception.Message)>" }
    }
    $visited = [System.Collections.Generic.HashSet[int]]::new()
    $processId = $PID
    while ($processesById.ContainsKey($processId) -and $visited.Add($processId)) {
        $process = $processesById[$processId]
        $processPath = [string]$process.ExecutablePath
        if (-not [string]::IsNullOrWhiteSpace($processPath)) {
            $processFullPath = [System.IO.Path]::GetFullPath($processPath)
            foreach ($hostFullPath in $hostFullPaths) {
                if ([string]::Equals($processFullPath, $hostFullPath, [System.StringComparison]::OrdinalIgnoreCase)) {
                    return [pscustomobject]@{ Id = [int]$process.ProcessId; Path = $processFullPath }
                }
            }
        }
        $processId = [int]$process.ParentProcessId
    }
    return $null
}

function Format-ProcessProof {
    param(
        [object[]]$Processes
    )

    if ($Processes.Count -eq 0) {
        return "<none>"
    }

    return (($Processes | ForEach-Object { "pid=$($_.Id)" }) -join ", ")
}

function Get-LiveProcessesById {
    param(
        [object[]]$Processes
    )

    return @(
        foreach ($candidate in $Processes) {
            $process = $null
            try {
                $process = Get-Process -Id ([int]$candidate.Id) -ErrorAction Stop
            }
            catch {
                continue
            }
            try {
                if ($process.HasExited) {
                    continue
                }
                $processPath = $process.Path
                $processStartTimeUtcTicks = $process.StartTime.ToUniversalTime().Ticks
                if ([string]::IsNullOrWhiteSpace($processPath)) {
                    if ($process.HasExited) {
                        continue
                    }
                    throw "Process executable path is unavailable."
                }
                if (
                    [string]::Equals(
                        [System.IO.Path]::GetFullPath($processPath),
                        [System.IO.Path]::GetFullPath([string]$candidate.Path),
                        [System.StringComparison]::OrdinalIgnoreCase
                    ) -and
                    $processStartTimeUtcTicks -eq [int64]$candidate.StartTimeUtcTicks
                ) {
                    $process
                    $process = $null
                }
            }
            catch {
                try {
                    if ($process.HasExited) {
                        continue
                    }
                }
                catch {
                }
                throw "Could not revalidate process identity for pid=$($candidate.Id): $($_.Exception.Message)"
            }
            finally {
                if ($null -ne $process) {
                    $process.Dispose()
                }
            }
        }
    )
}

function Stop-RunningCodexTargetProcesses {
    param(
        [object[]]$Processes,
        [int]$TimeoutSeconds,
        [switch]$Force
    )

    if ($Processes.Count -eq 0) {
        return
    }

    Assert-CodexProcessesMayBeStopped -Processes $Processes -Force:$Force
    Write-ProofLine "closeRunningTarget" "requested: $(Format-ProcessProof $Processes); timeoutSeconds=$TimeoutSeconds"

    $closeDeadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    foreach ($candidate in $Processes) {
        $matchingProcesses = @(Get-LiveProcessesById -Processes @($candidate))
        if ($matchingProcesses.Count -eq 0) {
            continue
        }
        $process = $matchingProcesses[0]
        try {
            if ($process.MainWindowHandle -eq [IntPtr]::Zero) {
                continue
            }
            [void]$process.CloseMainWindow()
            $remainingMilliseconds = [Math]::Max(
                0,
                [int][Math]::Ceiling(($closeDeadline - [DateTime]::UtcNow).TotalMilliseconds)
            )
            [void]$process.WaitForExit($remainingMilliseconds)
        }
        catch {
        }
        finally {
            $process.Dispose()
        }
    }

    $liveProcesses = @(Get-LiveProcessesById -Processes $Processes)
    $fallbackProcesses = [System.Collections.Generic.List[object]]::new()
    try {
        if ($liveProcesses.Count -gt 0) {
            Write-ProofLine "closeRunningTargetForce" (Format-ProcessProof $liveProcesses)
            foreach ($process in $liveProcesses) {
                try {
                    Stop-Process -InputObject $process -Force -ErrorAction Stop
                }
                catch {
                }
            }
        }

        $forceDeadline = [DateTime]::UtcNow.AddSeconds(5)
        $remainingProcesses = [System.Collections.Generic.List[object]]::new()
        foreach ($process in $liveProcesses) {
            try {
                $remainingMilliseconds = [Math]::Max(
                    0,
                    [int][Math]::Ceiling(
                        ($forceDeadline - [DateTime]::UtcNow).TotalMilliseconds
                    )
                )
                if (-not $process.HasExited) {
                    [void]$process.WaitForExit($remainingMilliseconds)
                }
                if (-not $process.HasExited) {
                    $remainingProcesses.Add($process)
                }
            }
            catch {
                $candidate = @(
                    $Processes | Where-Object { [int]$_.Id -eq [int]$process.Id }
                )
                $fallback = @(Get-LiveProcessesById -Processes $candidate)
                foreach ($fallbackProcess in $fallback) {
                    $fallbackProcesses.Add($fallbackProcess)
                    $remainingProcesses.Add($fallbackProcess)
                }
            }
        }

        if ($remainingProcesses.Count -eq 0) {
            Write-ProofLine "closeRunningTargetResult" "closed"
            return
        }
        throw "Failed to close target Codex binary after $TimeoutSeconds seconds ($((Format-ProcessProof $remainingProcesses)))."
    }
    finally {
        foreach ($process in $liveProcesses) {
            $process.Dispose()
        }
        foreach ($process in $fallbackProcesses) {
            $process.Dispose()
        }
    }
}

function Format-ProofValue {
    param(
        [object]$Value
    )

    if ($null -eq $Value) {
        return ""
    }

    return (([string]$Value) -replace "\s+", " ").Trim()
}

function Write-ProofLine {
    param(
        [string]$Name,
        [object]$Value
    )

    if ($Concise -and $VerbosePreference -ne "Continue" -and $Name -notin @(
        "action", "targetPath", "buildCommand", "replace", "publishCommitted",
        "desktopRestart", "restartRequired", "rollback", "bundleTransactionRecovery",
        "doctorCommand", "activation", "activationCommand"
    )) {
        return
    }

    Write-Output "$Name`: $(Format-ProofValue $Value)"
}

function Get-CodexDesktopLaunchCommand {
    if ($PublishForkFrontend) {
        return ('"{0}"' -f (Join-Path $ForkRoot "Launch Codex Fork.cmd"))
    }
    return "explorer.exe shell:AppsFolder\$CodexDesktopAppId"
}

function Get-CodexDesktopPackageProof {
    if ($PublishForkFrontend) {
        return "local fork: $ForkRoot"
    }
    $package = Get-CodexDesktopPackage
    if ($package -is [string]) {
        return $package
    }

    if ($null -eq $package) {
        return "<not installed>"
    }

    return "$($package.PackageFullName); installLocation=$($package.InstallLocation)"
}

function Get-CodexDesktopPackage {
    if ($script:CodexDesktopPackageCacheResolved) {
        return $script:CodexDesktopPackageCache
    }

    $script:CodexDesktopPackageCacheResolved = $true
    $getAppxPackage = Get-Command Get-AppxPackage -ErrorAction SilentlyContinue
    if ($null -eq $getAppxPackage) {
        $script:CodexDesktopPackageCache = "<unavailable: Get-AppxPackage not found>"
        return $script:CodexDesktopPackageCache
    }

    try {
        $packages = @(Get-AppxPackage -Name $CodexDesktopPackageName -ErrorAction Stop)
    }
    catch {
        $script:CodexDesktopPackageCache = "<unavailable: $($_.Exception.Message)>"
        return $script:CodexDesktopPackageCache
    }

    if ($packages.Count -eq 0) {
        $script:CodexDesktopPackageCache = $null
        return $null
    }

    $script:CodexDesktopPackageCache = $packages |
        Sort-Object -Property Version -Descending |
        Select-Object -First 1

    return $script:CodexDesktopPackageCache
}

function Get-CodexDesktopExecutableProof {
    if ($PublishForkFrontend) {
        return (Join-Path $ForkRoot "app\ChatGPT.exe")
    }
    $package = Get-CodexDesktopPackage
    if ($package -is [string]) {
        return $package
    }

    if ($null -eq $package) {
        return "<not installed>"
    }

    $manifestPath = Join-Path $package.InstallLocation "AppxManifest.xml"
    $relativeExecutable = $null
    if (Test-Path -LiteralPath $manifestPath -PathType Leaf) {
        try {
            [xml]$manifest = Get-Content -LiteralPath $manifestPath -Raw
            $applicationId = ($CodexDesktopAppId -split "!", 2)[1]
            $application = @($manifest.Package.Applications.Application) |
                Where-Object { [string]$_.Id -eq $applicationId } |
                Select-Object -First 1
            $relativeExecutable = [string]$application.Executable
        }
        catch {
            return "<unavailable: could not read $manifestPath`: $($_.Exception.Message)>"
        }
    }

    if ([string]::IsNullOrWhiteSpace($relativeExecutable)) {
        $relativeExecutable = "app\Codex.exe"
    }
    $relativeExecutable = $relativeExecutable.Replace(
        "/",
        [System.IO.Path]::DirectorySeparatorChar
    )
    $path = Join-Path $package.InstallLocation $relativeExecutable

    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
        return "<missing: $path>"
    }

    return $path
}

function Invoke-ForkFrontendPublish {
    # The fork owns cumulative packaging, source freshness, integrity and rollback.
    # Never copy app.asar here or close the fork to bypass its running-app guard.
    $arguments = @("-B", (Join-Path $ForkRoot "patches\deployment.py"), "publish")
    if ($DryRun) { $arguments += "--dry-run" }
    # Let the frontend owner select its canonical runtime or inherit an explicit override.
    $output = @(& python @arguments)
    $frontendExit = $LASTEXITCODE
    if ($frontendExit -ne 0) {
        throw "Fork frontend publish failed; no Desktop restart attempted. $($output -join [Environment]::NewLine)"
    }
    $result = $output[-1] | ConvertFrom-Json
    foreach ($line in @($output | Select-Object -SkipLast 1)) { Write-Host $line }
    $state = if ($DryRun -and $result.changed) { "would install" } elseif ($result.changed) { "installed" } else { "already current" }
    Write-Host "frontendPublish: $state KD v$($result.kdVersion)"
    if ($result.bundle) { Write-Host "frontendRollbackBundle: $($result.bundle)" }
    return [bool]$result.changed
}

function Write-DesktopProof {
    Write-ProofLine "desktopAppPackage" (Get-CodexDesktopPackageProof)
    Write-ProofLine "desktopAppExecutable" (Get-CodexDesktopExecutableProof)
    Write-ProofLine "desktopAppLaunchCommand" (Get-CodexDesktopLaunchCommand)
}

function Normalize-PathForEnvironmentComparison {
    param(
        [AllowNull()]
        [string]$Path
    )

    if ([string]::IsNullOrWhiteSpace($Path)) {
        return ""
    }

    $trimmed = [System.Environment]::ExpandEnvironmentVariables($Path.Trim().Trim('"'))
    try {
        return [System.IO.Path]::GetFullPath($trimmed).TrimEnd(
            [System.IO.Path]::DirectorySeparatorChar,
            [System.IO.Path]::AltDirectorySeparatorChar
        )
    }
    catch {
        return $trimmed.TrimEnd("\", "/")
    }
}

function Remove-PathListEntry {
    param(
        [AllowNull()]
        [string]$PathValue,
        [string]$EntryToRemove
    )

    $entryKey = Normalize-PathForEnvironmentComparison -Path $EntryToRemove
    $parts = @()
    $removedCount = 0

    $pathList = if ($null -eq $PathValue) { "" } else { $PathValue }
    foreach ($entry in ($pathList -split ";")) {
        if ([string]::IsNullOrWhiteSpace($entry)) {
            continue
        }

        $entryPathKey = Normalize-PathForEnvironmentComparison -Path $entry
        if ([string]::Equals($entryPathKey, $entryKey, [System.StringComparison]::OrdinalIgnoreCase)) {
            $removedCount += 1
            continue
        }

        $parts += $entry
    }

    return [pscustomobject]@{
        Value = ($parts -join ";")
        RemovedCount = $removedCount
    }
}

function Set-EnvironmentVariableForTarget {
    param(
        [string]$Name,
        [AllowNull()]
        [object]$Value,
        [ValidateSet("User", "Process")]
        [string]$Target
    )

    $environmentValue = if ($null -eq $Value) { $null } else { [string]$Value }
    [System.Environment]::SetEnvironmentVariable($Name, $environmentValue, $Target)
}

function Get-PathEnvironmentVariableForTarget {
    param(
        [ValidateSet("User", "Process")]
        [string]$Target
    )

    if ($Target -eq "Process") {
        return [System.Environment]::GetEnvironmentVariable("Path", "Process")
    }

    $environmentKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment", $false)
    if ($null -eq $environmentKey) {
        return $null
    }
    try {
        return [string]$environmentKey.GetValue(
            "Path",
            $null,
            [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames
        )
    }
    finally {
        $environmentKey.Dispose()
    }
}

function Set-PathEnvironmentVariableForTarget {
    param(
        [AllowNull()]
        [object]$Value,
        [ValidateSet("User", "Process")]
        [string]$Target
    )

    if ($Target -eq "Process") {
        $pathValue = if ($null -eq $Value) { $null } else { [string]$Value }
        [System.Environment]::SetEnvironmentVariable("Path", $pathValue, "Process")
        return
    }

    $environmentKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment", $true)
    if ($null -eq $environmentKey) {
        throw "Could not open HKCU:\Environment for writing."
    }
    try {
        if ($null -eq $Value) {
            $environmentKey.DeleteValue("Path", $false)
            return
        }
        $environmentKey.SetValue(
            "Path",
            [string]$Value,
            [Microsoft.Win32.RegistryValueKind]::ExpandString
        )
    }
    finally {
        $environmentKey.Dispose()
    }
}

function Get-LocalPublishBuildInputFingerprint {
    param(
        [string]$RepoRoot
    )

    $snapshot = Get-LocalPublishBuildInputSnapshot -RepoRoot $RepoRoot
    if ($null -eq $snapshot) {
        return $null
    }
    return $snapshot.Fingerprint
}

function Get-DesktopEnvironmentRoutingSnapshot {
    param(
        [ValidateSet("User", "Process")]
        [string]$EnvironmentTarget
    )

    $snapshot = [ordered]@{
        EnvironmentTarget = $EnvironmentTarget
        CliPath = [System.Environment]::GetEnvironmentVariable(
            "CODEX_CLI_PATH",
            $EnvironmentTarget
        )
        CodexHome = [System.Environment]::GetEnvironmentVariable(
            "CODEX_HOME",
            $EnvironmentTarget
        )
        CodexSqliteHome = [System.Environment]::GetEnvironmentVariable(
            "CODEX_SQLITE_HOME",
            $EnvironmentTarget
        )
        Path = Get-PathEnvironmentVariableForTarget -Target $EnvironmentTarget
        ProcessCliPath = $null
        ProcessCodexHome = $null
        ProcessCodexSqliteHome = $null
    }
    if ($EnvironmentTarget -eq "User") {
        $snapshot.ProcessCliPath = [System.Environment]::GetEnvironmentVariable(
            "CODEX_CLI_PATH",
            "Process"
        )
        $snapshot.ProcessCodexHome = [System.Environment]::GetEnvironmentVariable(
            "CODEX_HOME",
            "Process"
        )
        $snapshot.ProcessCodexSqliteHome = [System.Environment]::GetEnvironmentVariable(
            "CODEX_SQLITE_HOME",
            "Process"
        )
    }

    return [pscustomobject]$snapshot
}

function Restore-DesktopEnvironmentRouting {
    param(
        [object]$Snapshot,
        [switch]$SkipPath
    )

    $failures = [System.Collections.Generic.List[string]]::new()
    $targetValues = @(
        [pscustomobject]@{ Name = "CODEX_CLI_PATH"; Value = $Snapshot.CliPath },
        [pscustomobject]@{ Name = "CODEX_HOME"; Value = $Snapshot.CodexHome },
        [pscustomobject]@{
            Name = "CODEX_SQLITE_HOME"
            Value = $Snapshot.CodexSqliteHome
        }
    )
    foreach ($entry in $targetValues) {
        try {
            Set-EnvironmentVariableForTarget `
                -Name $entry.Name `
                -Value $entry.Value `
                -Target $Snapshot.EnvironmentTarget
        }
        catch {
            $failures.Add(
                "$($Snapshot.EnvironmentTarget) $($entry.Name): $($_.Exception.Message)"
            )
        }
    }
    if (-not $SkipPath) {
        try {
            Set-PathEnvironmentVariableForTarget `
                -Value $Snapshot.Path `
                -Target $Snapshot.EnvironmentTarget
        }
        catch {
            $failures.Add(
                "$($Snapshot.EnvironmentTarget) Path: $($_.Exception.Message)"
            )
        }
    }

    if ($Snapshot.EnvironmentTarget -eq "User") {
        $processValues = @(
            [pscustomobject]@{
                Name = "CODEX_CLI_PATH"
                Value = $Snapshot.ProcessCliPath
            },
            [pscustomobject]@{
                Name = "CODEX_HOME"
                Value = $Snapshot.ProcessCodexHome
            },
            [pscustomobject]@{
                Name = "CODEX_SQLITE_HOME"
                Value = $Snapshot.ProcessCodexSqliteHome
            }
        )
        foreach ($entry in $processValues) {
            try {
                Set-EnvironmentVariableForTarget `
                    -Name $entry.Name `
                    -Value $entry.Value `
                    -Target "Process"
            }
            catch {
                $failures.Add("Process $($entry.Name): $($_.Exception.Message)")
            }
        }
    }

    if ($failures.Count -gt 0) {
        throw "Desktop routing rollback failed: $($failures -join '; ')"
    }

    Write-ProofLine "desktopRoutingRollback" "restored"
    if ($Snapshot.EnvironmentTarget -eq "User") {
        try {
            Write-ProofLine "desktopRoutingRollbackBroadcast" $(if (Send-EnvironmentChangedBroadcast) { "sent" } else { "failed" })
        }
        catch {
            Write-ProofLine "desktopRoutingRollbackBroadcast" "failed: $($_.Exception.Message)"
        }
    }
}

function Send-EnvironmentChangedBroadcast {
    if (-not ("CodexPublish.NativeMethods" -as [type])) {
        Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;

namespace CodexPublish {
    public static class NativeMethods {
        [DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Auto)]
        public static extern IntPtr SendMessageTimeout(
            IntPtr hWnd,
            uint Msg,
            UIntPtr wParam,
            string lParam,
            uint fuFlags,
            uint uTimeout,
            out UIntPtr lpdwResult);
    }
}
"@
    }

    $result = [UIntPtr]::Zero
    $sendResult = [CodexPublish.NativeMethods]::SendMessageTimeout(
        [IntPtr]0xffff,
        0x001a,
        [UIntPtr]::Zero,
        "Environment",
        0x0002,
        5000,
        [ref]$result
    )
    return $sendResult -ne [IntPtr]::Zero
}

function Get-DesktopRoutingJournalPath {
    # User routing outlives a choice of InstallDir. Keep one per-user
    # participant record so the next publisher can recover its owning bundle.
    $localAppData = [Environment]::GetFolderPath([Environment+SpecialFolder]::LocalApplicationData)
    if (-not $localAppData) { throw "Could not locate LocalApplicationData for Desktop routing recovery." }
    $root = Join-Path $localAppData "CodexLocalPublish"
    $path = Join-Path $root "desktop-routing.transaction.json"
    foreach ($candidate in @($root, $path)) {
        if ((Test-Path -LiteralPath $candidate) -and
            ((Get-Item -LiteralPath $candidate -Force).Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "Refusing Desktop routing journal through a reparse point: $candidate"
        }
    }
    return $path
}

function Get-DesktopUserRoutingValue {
    param([Microsoft.Win32.RegistryKey]$Key, [string]$Name)

    if ($null -eq $Key) { return [pscustomobject]@{ Value = $null; Kind = $null } }
    $value = $Key.GetValue($Name, $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
    return [pscustomobject]@{ Value = $value; Kind = if ($null -ne $value) { $Key.GetValueKind($Name).ToString() } }
}

function Test-DesktopRoutingValueEqual {
    param([object]$First, [object]$Second)
    return $First.Kind -ceq $Second.Kind -and [object]::Equals($First.Value, $Second.Value)
}

function Set-DesktopUserRoutingValue {
    param([Microsoft.Win32.RegistryKey]$Key, [string]$Name, [object]$State)
    if ($null -eq $State.Value) { $Key.DeleteValue($Name, $false) }
    else { $Key.SetValue($Name, $State.Value, [Microsoft.Win32.RegistryValueKind]$State.Kind) }
    $Key.Flush()
}

function Read-CodexDesktopRoutingJournal {
    $path = Get-DesktopRoutingJournalPath
    if (-not (Test-Path -LiteralPath $path)) { return $null }
    $record = Get-Content -LiteralPath $path -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($record.SchemaVersion -ne 1 -or [string]$record.TransactionId -cnotmatch '\A[0-9a-f]{32}\z' -or
        $record.BundleJournalPath -isnot [string] -or -not [IO.Path]::IsPathRooted($record.BundleJournalPath) -or
        $record.Entries -isnot [array] -or $record.Entries.Count -notin (1..4) -or
        ($record.Armed -isnot [int] -and $record.Armed -isnot [long]) -or
        $record.Armed -lt 0 -or $record.Armed -gt $record.Entries.Count) {
        throw "Invalid Desktop routing journal: $path"
    }
    $names = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    foreach ($entry in $record.Entries) {
        if ($entry.Name -cnotin @("CODEX_CLI_PATH", "CODEX_HOME", "CODEX_SQLITE_HOME", "Path") -or -not $names.Add($entry.Name) -or
            $entry.After.Kind -cne $(if ($entry.Name -ceq "Path") { "ExpandString" } else { "String" }) -or
            $entry.After.Value -isnot [string] -or
            ($null -eq $entry.Before.Value -and $null -ne $entry.Before.Kind) -or
            ($null -ne $entry.Before.Value -and ($entry.Before.Value -isnot [string] -or $entry.Before.Kind -cnotin @("String", "ExpandString")))) {
            throw "Invalid Desktop routing journal entry: $path"
        }
    }
    $record.JournalPath = $path
    return $record
}

function Enter-CodexUserActivationMutex {
    # The standalone installer uses this same per-user mutex for its User PATH
    # read/modify/write. Keep the name and SID format in sync with install.ps1.
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    try { $name = 'Global\OpenAI.Codex.StandaloneInstaller.' + $identity.User.Value }
    finally { $identity.Dispose() }

    $mutex = [Threading.Mutex]::new($false, $name)
    try {
        try { $acquired = $mutex.WaitOne([TimeSpan]::FromSeconds(120)) }
        catch [Threading.AbandonedMutexException] { $acquired = $true }
        if (-not $acquired) {
            throw "Timed out waiting for the shared Codex activation lock."
        }
        return $mutex
    }
    catch {
        $mutex.Dispose()
        throw
    }
}

function Exit-CodexUserActivationMutex {
    param([AllowNull()][Threading.Mutex]$Mutex)

    if ($null -eq $Mutex) { return }
    try { $Mutex.ReleaseMutex() }
    finally { $Mutex.Dispose() }
}

function Restore-CodexDesktopUserRouting {
    param([object]$Record)

    # This can also run at startup, without the lock for a new publication.
    $activationMutex = Enter-CodexUserActivationMutex
    $key = $null
    $restored = 0
    try {
        $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment", $true)
        for ($i = $Record.Armed - 1; $i -ge 0; $i -= 1) {
            $entry = $Record.Entries[$i]
            # Don't clobber a later edit. Compare while owning the shared mutex.
            if (Test-DesktopRoutingValueEqual (Get-DesktopUserRoutingValue $key $entry.Name) $entry.After) {
                Set-DesktopUserRoutingValue $key $entry.Name $entry.Before
                $restored += 1
            }
        }
    }
    finally {
        try { if ($null -ne $key) { $key.Dispose() } }
        finally { Exit-CodexUserActivationMutex -Mutex $activationMutex }
    }
    Write-ProofLine "desktopUserRoutingRollback" "$restored value(s) restored"
    # A previous recovery may have restored the values but not yet notified Desktop.
    try {
        Write-ProofLine "desktopRoutingRollbackBroadcast" $(if (Send-EnvironmentChangedBroadcast) { "sent" } else { "failed" })
    }
    catch {
        Write-ProofLine "desktopRoutingRollbackBroadcast" "failed: $($_.Exception.Message)"
    }
}

function Save-CodexDesktopUserRouting {
    param([object]$Transaction, [object[]]$Entries)

    $routingPath = Get-DesktopRoutingJournalPath
    if (Test-Path -LiteralPath $routingPath) {
        throw "A Desktop routing transaction still needs recovery: $routingPath"
    }
    # The bundle journal already exists. Its Committed phase is also the
    # commit point for this per-user participant's registry writes.
    $record = [pscustomobject]@{
        SchemaVersion = 1; TransactionId = $Transaction.TransactionId; JournalPath = $routingPath
        BundleJournalPath = $Transaction.JournalPath; Entries = $Entries; Armed = 0
    }
    Write-CodexPublishTransactionJournal -Transaction $record
    return $record
}

function Sync-DesktopLocalCliRouting {
    param(
        [string]$TargetPath,
        [string]$InstallDir,
        [string]$LocalCodexHome,
        [string]$LocalCodexSqliteHome,
        [switch]$DryRun,
        [ValidateSet("User", "Process")]
        [string]$EnvironmentTarget,
        [ref]$Result,
        [ref]$Transaction,
        [string]$BundleJournalPath
    )

    Write-ProofLine "desktopLocalCliRouting" "enabled"
    Write-ProofLine "localCodexHome" $LocalCodexHome
    Write-ProofLine "localCodexHomeScope" $EnvironmentTarget
    Ensure-LocalCodexHomeDirectory -Path $LocalCodexHome -DryRun:$DryRun
    Write-ProofLine "localCodexSqliteHome" $LocalCodexSqliteHome
    Write-ProofLine "localCodexSqliteHomeScope" $EnvironmentTarget
    Ensure-LocalCodexSqliteHomeDirectory -Path $LocalCodexSqliteHome -DryRun:$DryRun
    Write-ProofLine "desktopCliPathEnvName" "CODEX_CLI_PATH"
    Write-ProofLine "desktopCliPathEnvTarget" $TargetPath
    Write-ProofLine "desktopCliPathEnvScope" $EnvironmentTarget

    $userBefore = @{}
    if ($EnvironmentTarget -eq "User") {
        $readKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment", $false)
        try {
            foreach ($name in @("CODEX_CLI_PATH", "CODEX_HOME", "CODEX_SQLITE_HOME", "Path")) {
                $userBefore[$name] = Get-DesktopUserRoutingValue $readKey $name
            }
        }
        finally { if ($null -ne $readKey) { $readKey.Dispose() } }
    }
    $currentCliPath = if ($EnvironmentTarget -eq "User") { $userBefore.CODEX_CLI_PATH.Value } else {
        [System.Environment]::GetEnvironmentVariable("CODEX_CLI_PATH", "Process")
    }
    $cliPathAlreadyCurrent = [string]::Equals(
        (Normalize-PathForEnvironmentComparison -Path $currentCliPath),
        (Normalize-PathForEnvironmentComparison -Path $TargetPath),
        [System.StringComparison]::OrdinalIgnoreCase
    )
    Write-ProofLine "desktopCliPathEnvBefore" $(if ([string]::IsNullOrWhiteSpace($currentCliPath)) { "<unset>" } else { $currentCliPath })

    $currentLocalCodexHome = if ($EnvironmentTarget -eq "User") { $userBefore.CODEX_HOME.Value } else {
        [System.Environment]::GetEnvironmentVariable("CODEX_HOME", "Process")
    }
    $localCodexHomeAlreadyCurrent = [string]::Equals(
        (Normalize-PathForEnvironmentComparison -Path $currentLocalCodexHome),
        (Normalize-PathForEnvironmentComparison -Path $LocalCodexHome),
        [System.StringComparison]::OrdinalIgnoreCase
    )
    Write-ProofLine "localCodexHomeBefore" $(if ([string]::IsNullOrWhiteSpace($currentLocalCodexHome)) { "<unset>" } else { $currentLocalCodexHome })

    $currentLocalCodexSqliteHome = if ($EnvironmentTarget -eq "User") { $userBefore.CODEX_SQLITE_HOME.Value } else {
        [System.Environment]::GetEnvironmentVariable("CODEX_SQLITE_HOME", "Process")
    }
    $localCodexSqliteHomeAlreadyCurrent = [string]::Equals(
        (Normalize-PathForEnvironmentComparison -Path $currentLocalCodexSqliteHome),
        (Normalize-PathForEnvironmentComparison -Path $LocalCodexSqliteHome),
        [System.StringComparison]::OrdinalIgnoreCase
    )
    Write-ProofLine "localCodexSqliteHomeBefore" $(if ([string]::IsNullOrWhiteSpace($currentLocalCodexSqliteHome)) { "<unset>" } else { $currentLocalCodexSqliteHome })

    $cliChanged = -not ($cliPathAlreadyCurrent -and $localCodexHomeAlreadyCurrent -and $localCodexSqliteHomeAlreadyCurrent)
    $pathBefore = if ($EnvironmentTarget -eq "User") { $userBefore.Path.Value } else {
        Get-PathEnvironmentVariableForTarget -Target "Process"
    }
    $pathResult = Remove-PathListEntry -PathValue $pathBefore -EntryToRemove $InstallDir
    if (-not $DryRun -and $EnvironmentTarget -eq "User" -and ($cliChanged -or $pathResult.RemovedCount -gt 0)) {
        $expected = [ordered]@{}
        if ($cliChanged) {
            $expected["CODEX_CLI_PATH"] = $TargetPath
            $expected["CODEX_HOME"] = $LocalCodexHome
            $expected["CODEX_SQLITE_HOME"] = $LocalCodexSqliteHome
        }
        if ($pathResult.RemovedCount -gt 0) { $expected["Path"] = $pathResult.Value }
        $entries = @(
            foreach ($name in $expected.Keys) {
                $before = $userBefore[$name]
                if ($null -ne $before.Value -and ($before.Value -isnot [string] -or $before.Kind -cnotin @("String", "ExpandString"))) {
                    throw "Cannot preserve the existing User $name registry value type for Desktop routing rollback."
                }
                $after = [pscustomobject]@{
                    Value = [string]$expected[$name]
                    Kind = if ($name -ceq "Path") { "ExpandString" } else { "String" }
                }
                if (-not (Test-DesktopRoutingValueEqual $before $after)) {
                    [pscustomobject]@{ Name = $name; Before = $before; After = $after }
                }
            }
        )
        if ($entries.Count -gt 0) {
            if ($null -eq $Transaction.Value) {
                $Transaction.Value = New-CodexRuntimeBundleTransaction -JournalPath $BundleJournalPath -InstallDir $InstallDir -RoutingOnly
            }
            $record = Save-CodexDesktopUserRouting -Transaction $Transaction.Value -Entries $entries
            $writeKey = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey("Environment")
            try {
                foreach ($entry in $entries) {
                    if (-not (Test-DesktopRoutingValueEqual (Get-DesktopUserRoutingValue $writeKey $entry.Name) $entry.Before)) {
                        throw "User $($entry.Name) changed while preparing Desktop routing. Rerun the publisher."
                    }
                    # Journal this specific write only after confirming its prior
                    # value; never restore work we did not get as far as arming.
                    $record.Armed += 1
                    Write-CodexPublishTransactionJournal -Transaction $record
                    Set-DesktopUserRoutingValue $writeKey $entry.Name $entry.After
                }
            }
            finally { $writeKey.Dispose() }
        }
    }

    if (-not $cliChanged) {
        Write-ProofLine "desktopCliPathEnvAction" "already current"
    }
    elseif ($DryRun) {
        Write-ProofLine "desktopCliPathEnvAction" "would set"
    }
    else {
        if ($EnvironmentTarget -eq "Process") {
            Set-EnvironmentVariableForTarget `
                -Name "CODEX_CLI_PATH" `
                -Value $TargetPath `
                -Target $EnvironmentTarget
            Set-EnvironmentVariableForTarget `
                -Name "CODEX_HOME" `
                -Value $LocalCodexHome `
                -Target $EnvironmentTarget
            Set-EnvironmentVariableForTarget `
                -Name "CODEX_SQLITE_HOME" `
                -Value $LocalCodexSqliteHome `
                -Target $EnvironmentTarget
        }
        Write-ProofLine "desktopCliPathEnvAction" "set"
    }

    if (-not $DryRun -and $EnvironmentTarget -eq "User") {
        Set-EnvironmentVariableForTarget `
            -Name "CODEX_CLI_PATH" `
            -Value $TargetPath `
            -Target "Process"
        Set-EnvironmentVariableForTarget `
            -Name "CODEX_HOME" `
            -Value $LocalCodexHome `
            -Target "Process"
        Set-EnvironmentVariableForTarget `
            -Name "CODEX_SQLITE_HOME" `
            -Value $LocalCodexSqliteHome `
            -Target "Process"
    }

    Write-ProofLine "desktopUserPathLocalBin" $InstallDir
    Write-ProofLine "desktopUserPathLocalBinScope" $EnvironmentTarget
    if ($pathResult.RemovedCount -eq 0) {
        Write-ProofLine "desktopUserPathLocalBinAction" "already absent"
    }
    elseif ($DryRun) {
        Write-ProofLine "desktopUserPathLocalBinAction" "would remove $($pathResult.RemovedCount) entr$(if ($pathResult.RemovedCount -eq 1) { 'y' } else { 'ies' })"
    }
    else {
        if ($EnvironmentTarget -eq "Process") {
            Set-PathEnvironmentVariableForTarget -Value $pathResult.Value -Target "Process"
        }
        Write-ProofLine "desktopUserPathLocalBinAction" "removed $($pathResult.RemovedCount) entr$(if ($pathResult.RemovedCount -eq 1) { 'y' } else { 'ies' })"
    }

    $changed = (-not $cliPathAlreadyCurrent) -or (-not $localCodexHomeAlreadyCurrent) -or (-not $localCodexSqliteHomeAlreadyCurrent) -or ($pathResult.RemovedCount -gt 0)
    if (-not $DryRun -and $changed -and $EnvironmentTarget -eq "User") {
        try {
            if (Send-EnvironmentChangedBroadcast) {
                Write-ProofLine "desktopEnvironmentBroadcast" "sent"
            }
            else {
                Write-ProofLine "desktopEnvironmentBroadcast" "failed"
            }
        }
        catch {
            Write-ProofLine "desktopEnvironmentBroadcast" "failed: $($_.Exception.Message)"
        }
    }
    elseif ($DryRun -and $changed -and $EnvironmentTarget -eq "User") {
        Write-ProofLine "desktopEnvironmentBroadcast" "would send"
    }
    else {
        Write-ProofLine "desktopEnvironmentBroadcast" "skipped"
    }

    $Result.Value = [pscustomobject]@{
        Changed = $changed
        RestartRequired = $changed
    }
}

function Ensure-LocalCodexDirectory {
    param(
        [string]$Path,
        [string]$DirectoryName,
        [string]$ProofName,
        [switch]$DryRun
    )
    if ([string]::IsNullOrWhiteSpace($Path)) {
        throw "$DirectoryName is empty."
    }

    if (Test-Path -LiteralPath $Path -PathType Container) {
        Write-ProofLine $ProofName "already exists"
        return
    }

    if (Test-Path -LiteralPath $Path) {
        throw "$DirectoryName exists but is not a directory: $Path"
    }

    if ($DryRun) {
        Write-ProofLine $ProofName "would create"
        return
    }

    [System.IO.Directory]::CreateDirectory($Path) | Out-Null
    Write-ProofLine $ProofName "created"
}

function Ensure-LocalCodexHomeDirectory {
    param(
        [string]$Path,
        [switch]$DryRun
    )
    Ensure-LocalCodexDirectory -Path $Path -DirectoryName "LocalCodexHome" -ProofName "localCodexHomeAction" -DryRun:$DryRun
}

function Ensure-LocalCodexSqliteHomeDirectory {
    param(
        [string]$Path,
        [switch]$DryRun
    )
    Ensure-LocalCodexDirectory -Path $Path -DirectoryName "LocalCodexSqliteHome" -ProofName "localCodexSqliteHomeAction" -DryRun:$DryRun
}

function Get-CodexDesktopProcessesForPath {
    param([string]$DesktopPath)

    $processName = [System.IO.Path]::GetFileNameWithoutExtension($DesktopPath)
    return @(
        Get-Process $processName -ErrorAction SilentlyContinue |
            Where-Object {
                try {
                    [string]::Equals($_.Path, $DesktopPath, [System.StringComparison]::OrdinalIgnoreCase)
                }
                catch {
                    $false
                }
            }
    )
}

function Test-DesktopRuntimeProof {
    param(
        [string]$TargetPath,
        [string]$LocalCodexHome,
        [int]$TimeoutMilliseconds = 15000,
        [ref]$FailureReason,
        [ref]$ProofUnavailable,
        [switch]$WaitForConnection
    )

    if ($null -ne $FailureReason) {
        $FailureReason.Value = $null
    }
    if ($null -ne $ProofUnavailable) {
        $ProofUnavailable.Value = $false
    }

    try {
        if (-not (Test-Path -LiteralPath $TargetPath -PathType Leaf)) {
            throw "Local runtime target is missing: $TargetPath"
        }
        $overrides = @{ CODEX_CLI_PATH = $TargetPath }
        if ($PublishForkFrontend) {
            # Select the expected peer, not an attestation: doctor still verifies
            # live stdio handles, executable and creation identities itself.
            # BoundedProcess casts each value to string; a Join-Path result keeps its PSObject wrapper.
            $overrides["CODEX_DOCTOR_DESKTOP_PATH"] = [string](Get-CodexDesktopExecutableProof)
        }
        if (-not [string]::IsNullOrWhiteSpace($LocalCodexHome)) { $overrides["CODEX_HOME"] = $LocalCodexHome }
        $probe = Invoke-CodexPublishProbe -Executable $TargetPath -Arguments @("doctor", "--json", "--summary", "--runtime-only") `
            -EnvironmentOverrides $overrides -TimeoutMilliseconds $TimeoutMilliseconds
        $stdout = $probe.Stdout
        $stderr = $probe.Stderr
        $doctor = ConvertFrom-Json -InputObject $stdout -ErrorAction Stop
        if ($null -eq $doctor) {
            throw "Desktop runtime probe returned no JSON report (exit $($probe.ExitCode)): $($stderr.Trim())"
        }
        $checksProperty = $doctor.PSObject.Properties["checks"]
        if ($null -eq $checksProperty -or $null -eq $checksProperty.Value) {
            throw "Desktop runtime probe report is missing checks."
        }
        foreach ($checkId in @("local_publish.readiness", "desktop.runtime_chain")) {
            $checkProperty = $checksProperty.Value.PSObject.Properties[$checkId]
            if ($null -eq $checkProperty -or $null -eq $checkProperty.Value) {
                throw "Desktop runtime probe report is missing $checkId."
            }
            $statusProperty = $checkProperty.Value.PSObject.Properties["status"]
            if ($null -eq $statusProperty -or [string]$statusProperty.Value -ne "ok") {
                $summaryProperty = $checkProperty.Value.PSObject.Properties["summary"]
                if ($checkId -eq "desktop.runtime_chain" -and
                    $null -ne $summaryProperty -and
                    [string]$summaryProperty.Value -eq "Desktop GUI connection is unverified" -and
                    $null -ne $ProofUnavailable -and -not $WaitForConnection) {
                    $ProofUnavailable.Value = $true
                }
                $check = $checkProperty.Value | ConvertTo-Json -Compress -Depth 10
                throw "Desktop runtime probe rejected ${checkId}: $check"
            }
        }
        if ($probe.ExitCode -ne 0) {
            throw "Desktop runtime probe exited with $($probe.ExitCode): $($stderr.Trim())"
        }
        # Older doctors can report ok from backend-only metadata. Require the
        # versioned live peer contract and the specifically selected GUI identity.
        $proof = $checksProperty.Value.PSObject.Properties['desktop.runtime_chain'].Value.details
        if ($null -ne $proof -and
            $null -ne $proof.PSObject.Properties['Desktop GUI proof version'] -and
            [string]$proof.'Desktop GUI proof version' -eq '1' -and
            [string]$proof.'Desktop GUI binding' -eq 'verified live stdio peer' -and
            [string]::Equals([string]$proof.'Desktop GUI executable', (Get-CodexDesktopExecutableProof), [StringComparison]::OrdinalIgnoreCase)) {
            $gui = Get-Process -Id ([int]$proof.'Desktop GUI PID') -ErrorAction Stop
            try {
                if ([string]::Equals($gui.Path, [string]$proof.'Desktop GUI executable', [StringComparison]::OrdinalIgnoreCase) -and
                    $gui.StartTime.ToUniversalTime().ToFileTimeUtc() -eq [long]$proof.'Desktop GUI creation time') {
                    return $true
                }
            }
            finally { $gui.Dispose() }
        }
        if ($null -ne $ProofUnavailable) {
            $ProofUnavailable.Value = $true
        }
        throw "Desktop activation is unverified: the runtime probe supplies no checked GUI/backend creation identities or verified connection peer. A matching client name or independent app-server is insufficient."
    }
    catch {
        $cause = $_.Exception.GetBaseException()
        if ($cause.GetType().FullName -eq "CodexPublisher.UnconfirmedProbeCleanup") { throw }
        if ($null -ne $FailureReason) {
            $FailureReason.Value = $cause.Message
        }
        return $false
    }
}

function Assert-CodexProcessesMayBeStopped {
    param([object[]]$Processes, [switch]$Force)

    if ($Force) { return }
    # Executable identity does not establish CODEX_HOME or live turn state.
    # Do not infer liveness from historical rollout events (crashes leave starts
    # unmatched). Until there is a cross-home live-state contract, fail closed
    # for every process we would stop, including apparently idle processes.
    $live = @(Get-LiveProcessesById -Processes $Processes)
    try {
        if ($live.Count -gt 0) {
            throw "Activation deferred: Codex processes are still running ($(Format-ProcessProof $live)). Their home/chat state cannot be verified. Close them manually, or use -Force to explicitly allow interruption across all homes sharing this runtime."
        }
    }
    finally {
        foreach ($process in $live) { $process.Dispose() }
    }
}

function Start-ProcessWithoutInheritedHandles {
    param(
        [Parameter(Mandatory)][string]$FilePath,
        [Parameter(Mandatory)][string]$WorkingDirectory,
        [Parameter(Mandatory)][System.Collections.Generic.Dictionary[string, string]]$Environment
    )

    if (-not ("CodexPublish.DetachedProcess" -as [type])) {
        Add-Type -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;

namespace CodexPublish {
    public static class DetachedProcess {
        [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
        private struct StartupInfo {
            public int cb; public string lpReserved; public string lpDesktop; public string lpTitle;
            public int dwX; public int dwY; public int dwXSize; public int dwYSize;
            public int dwXCountChars; public int dwYCountChars; public int dwFillAttribute; public int dwFlags;
            public short wShowWindow; public short cbReserved2; public IntPtr lpReserved2;
            public IntPtr hStdInput; public IntPtr hStdOutput; public IntPtr hStdError;
        }

        [StructLayout(LayoutKind.Sequential)]
        private struct ProcessInformation {
            public IntPtr hProcess; public IntPtr hThread; public int dwProcessId; public int dwThreadId;
        }

        [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
        private static extern bool CreateProcessW(string lpApplicationName, StringBuilder lpCommandLine,
            IntPtr lpProcessAttributes, IntPtr lpThreadAttributes, bool bInheritHandles, uint dwCreationFlags,
            IntPtr lpEnvironment, string lpCurrentDirectory, ref StartupInfo lpStartupInfo,
            out ProcessInformation lpProcessInformation);

        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool CloseHandle(IntPtr hObject);

        // Starts a process that inherits no handles and receives exactly this environment.
        public static int Start(string path, string workingDirectory, IDictionary<string, string> environment) {
            var names = new List<string>(environment.Keys);
            names.Sort(StringComparer.OrdinalIgnoreCase);
            var block = new StringBuilder();
            foreach (var name in names) {
                block.Append(name).Append('=').Append(environment[name]).Append('\0');
            }
            block.Append('\0');
            var startup = new StartupInfo();
            startup.cb = Marshal.SizeOf(typeof(StartupInfo));
            ProcessInformation info;
            const uint CreateUnicodeEnvironment = 0x00000400;
            const uint CreateNoWindow = 0x08000000;
            IntPtr environmentBlock = Marshal.StringToHGlobalUni(block.ToString());
            try {
                if (!CreateProcessW(path, new StringBuilder("\"" + path + "\""), IntPtr.Zero, IntPtr.Zero, false,
                        CreateUnicodeEnvironment | CreateNoWindow, environmentBlock, workingDirectory,
                        ref startup, out info)) {
                    throw new Win32Exception(Marshal.GetLastWin32Error());
                }
            }
            finally {
                Marshal.FreeHGlobal(environmentBlock);
            }
            CloseHandle(info.hThread);
            CloseHandle(info.hProcess);
            return info.dwProcessId;
        }
    }
}
"@
    }

    [CodexPublish.DetachedProcess]::Start($FilePath, $WorkingDirectory, $Environment)
}
function Start-CodexDesktopProcess {
    param(
        [string]$DesktopPath,
        [string]$LocalCliPath,
        [string]$LocalCodexHome,
        [string]$LocalCodexSqliteHome
    )

    # Explorer activation delegates to the existing shell, whose environment
    # can predate this publish. Start the manifest executable with explicit
    # child routing so Desktop receives the selected binary and fork home.
    $environment = [System.Collections.Generic.Dictionary[string, string]]::new([StringComparer]::OrdinalIgnoreCase)
    foreach ($entry in [Environment]::GetEnvironmentVariables().GetEnumerator()) {
        $environment[[string]$entry.Key] = [string]$entry.Value
    }
    $environment["CODEX_CLI_PATH"] = $LocalCliPath
    $environment["CODEX_HOME"] = $LocalCodexHome
    $environment["CODEX_SQLITE_HOME"] = $LocalCodexSqliteHome
    # IDE extension tools may run under Electron's Node mode. Desktop must
    # initialize its GUI and identify its own app-server client.
    [void]$environment.Remove("ELECTRON_RUN_AS_NODE")
    [void]$environment.Remove("CODEX_INTERNAL_ORIGINATOR_OVERRIDE")
    # Desktop outlives this publish. A handle-inheriting start would also hand it the
    # caller's stdout pipe, so a piped publish would not finish until Desktop closed.
    try {
        [void](Start-ProcessWithoutInheritedHandles -FilePath $DesktopPath `
            -WorkingDirectory (Split-Path -Parent $DesktopPath) -Environment $environment)
    }
    catch {
        throw "Could not start Codex Desktop: $DesktopPath ($($_.Exception.Message))"
    }
}

function Restart-CodexDesktop {
    param(
        [switch]$DryRun,
        [switch]$Force,
        [string]$LocalCliPath,
        [string]$LocalCodexHome,
        [string]$LocalCodexSqliteHome,
        [ValidateRange(1, 120)]
        [int]$ActivationTimeoutSeconds = 60
    )

    $desktopPath = Get-CodexDesktopExecutableProof
    if ($desktopPath.StartsWith("<")) {
        Write-ProofLine "desktopRestart" "unavailable: $desktopPath"
        if ($DryRun) {
            return
        }
        throw "Codex Desktop is unavailable for the requested restart: $desktopPath"
    }

    if ($DryRun) {
        Write-ProofLine "desktopRestart" "not run"
        return
    }

    if ([string]::IsNullOrWhiteSpace($LocalCliPath)) {
        throw "LocalCliPath is required to prove the restarted Desktop fork runtime."
    }
    if ([string]::IsNullOrWhiteSpace($LocalCodexHome)) {
        throw "LocalCodexHome is required to prove the restarted Desktop fork runtime."
    }

    # Match on the resolved desktop executable path so codex CLI sessions
    # (same process name, different binary) are never killed.
    $desktopProcesses = @(
        Get-CodexDesktopProcessesForPath -DesktopPath $desktopPath |
            ForEach-Object {
                [pscustomobject]@{
                    Id = $_.Id
                    Path = $_.Path
                    StartTimeUtcTicks = $_.StartTime.ToUniversalTime().Ticks
                }
            }
    )
    Assert-CodexProcessesMayBeStopped -Processes $desktopProcesses -Force:$Force
    foreach ($process in @(Get-LiveProcessesById -Processes $desktopProcesses)) {
        try {
            Stop-Process -InputObject $process -ErrorAction SilentlyContinue
        }
        finally {
            $process.Dispose()
        }
    }

    $stopDeadline = [DateTime]::UtcNow.AddSeconds(5)
    do {
        $remainingDesktopProcesses = @(Get-LiveProcessesById -Processes $desktopProcesses)
        if ($remainingDesktopProcesses.Count -eq 0) {
            break
        }
        foreach ($process in $remainingDesktopProcesses) {
            $process.Dispose()
        }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $stopDeadline)
    if ($remainingDesktopProcesses.Count -gt 0) {
        throw "Codex Desktop did not exit before restart."
    }

    $runtimeReceiptPath = Join-Path $LocalCodexHome "runtime\desktop-app-server-runtime.json"
    Remove-Item -LiteralPath $runtimeReceiptPath -Force -ErrorAction SilentlyContinue
    if (Test-Path -LiteralPath $runtimeReceiptPath) {
        throw "Could not clear the stale Desktop runtime receipt before restart: $runtimeReceiptPath"
    }

    Start-CodexDesktopProcess `
        -DesktopPath $desktopPath `
        -LocalCliPath $LocalCliPath `
        -LocalCodexHome $LocalCodexHome `
        -LocalCodexSqliteHome $LocalCodexSqliteHome

    Wait-CodexDesktopRuntimeProof -DesktopPath $desktopPath -LocalCliPath $LocalCliPath `
        -LocalCodexHome $LocalCodexHome -RuntimeReceiptPath $runtimeReceiptPath `
        -ActivationTimeoutSeconds $ActivationTimeoutSeconds
    Write-ProofLine "desktopRestart" "restarted"
}

function Wait-CodexDesktopRuntimeProof {
    param(
        [string]$desktopPath,
        [string]$LocalCliPath,
        [string]$LocalCodexHome,
        [string]$RuntimeReceiptPath,
        [int]$ActivationTimeoutSeconds
    )

    # Cold GUI startup can precede app-server initialization by tens of seconds.
    # Share one monotonic deadline across discovery, receipt and live proof.
    $activation = [Diagnostics.Stopwatch]::StartNew()
    $budgetMilliseconds = $ActivationTimeoutSeconds * 1000
    $liveDesktopProcesses = @()
    do {
        $liveDesktopProcesses = @(
            Get-CodexDesktopProcessesForPath -DesktopPath $desktopPath
        )
        if ($liveDesktopProcesses.Count -gt 0) {
            break
        }
        Start-Sleep -Milliseconds 100
    } while ($activation.ElapsedMilliseconds -lt $budgetMilliseconds)
    if ($liveDesktopProcesses.Count -eq 0) {
        throw "Codex Desktop did not start before the bounded deadline."
    }

    # The old receipt was cleared before launch. Doctor requires a new one,
    # but only its live peer and build checks can establish activation.
    $runtimeProofUnavailable = $false
    $runtimeProofFailure = $null
    while ($activation.ElapsedMilliseconds -lt $budgetMilliseconds) {
        if (-not (Test-Path -LiteralPath $RuntimeReceiptPath -PathType Leaf)) {
            Start-Sleep -Milliseconds 100
            continue
        }
        $remainingMilliseconds = $budgetMilliseconds - $activation.ElapsedMilliseconds
        if ($remainingMilliseconds -le 0) { break }
        $probeFailure = $null
        if (
            (Test-DesktopRuntimeProof `
                -TargetPath $LocalCliPath `
                -LocalCodexHome $LocalCodexHome `
                -TimeoutMilliseconds ([Math]::Min(15000, [int]$remainingMilliseconds)) -WaitForConnection `
                -FailureReason ([ref]$probeFailure) `
                -ProofUnavailable ([ref]$runtimeProofUnavailable)) -and
            @(Get-CodexDesktopProcessesForPath -DesktopPath $desktopPath).Count -gt 0
        ) {
            return
        }
        if (-not $probeFailure) {
            $runtimeProofFailure = "Desktop exited after runtime verification."
        }
        elseif ($runtimeProofFailure -and $probeFailure -like 'Codex publisher probe exceeded *' -and $remainingMilliseconds -lt 15000) {
            # A short final attempt must not hide the last completed diagnostic.
            $runtimeProofFailure = "$runtimeProofFailure Final probe: $probeFailure"
        }
        else {
            $runtimeProofFailure = $probeFailure
        }
        if ($runtimeProofUnavailable) {
            # Repeating a probe cannot create the missing GUI/transport binding.
            break
        }
        Start-Sleep -Milliseconds 100
    }
    if (-not $runtimeProofFailure) {
        $runtimeProofFailure = "No new app-server runtime receipt was observed in time at $RuntimeReceiptPath."
    }
    throw "Codex Desktop started, but its runtime could not be verified within ${ActivationTimeoutSeconds}s: $runtimeProofFailure"
}

# Build environment, rusty_v8, and cargo invocation helpers.

function Set-ProcessEnvironmentVariable {
    param(
        [string]$Name,
        [AllowNull()]
        [object]$Value
    )

    if ($null -eq $Value) {
        # Binding null to the string parameter becomes an empty variable on
        # modern .NET. Remove it explicitly, without collapsing a real "".
        Remove-Item -LiteralPath "Env:$Name" -ErrorAction SilentlyContinue
        return
    }
    if ($Value -is [string] -and $Value.Length -eq 0) {
        # Older .NET versions otherwise remove inherited empty Cargo overrides.
        Set-CodexRustEmptyProcessEnvironmentVariable -Name $Name
        return
    }
    [System.Environment]::SetEnvironmentVariable($Name, [string]$Value, "Process")
}

function Enable-SccacheForPublish {
    param(
        [string]$RepoRoot,
        [bool]$DisableSccache = [bool]$NoSccache
    )

    if ($DisableSccache) {
        $reason = if ($NoSccache) {
            "disabled by -NoSccache"
        }
        else {
            "disabled for PGO builds"
        }
        Set-ProcessEnvironmentVariable -Name "RUSTC_WRAPPER" -Value $null
        Set-ProcessEnvironmentVariable -Name "CARGO_BUILD_RUSTC_WRAPPER" -Value $null
        Set-ProcessEnvironmentVariable -Name "RUSTC_WORKSPACE_WRAPPER" -Value $null
        Set-ProcessEnvironmentVariable -Name "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER" -Value $null
        Set-ProcessEnvironmentVariable -Name "SCCACHE_BASEDIRS" -Value $null
        Set-ProcessEnvironmentVariable -Name "SCCACHE_CACHE_SIZE" -Value $null
        Write-ProofLine "rustcWrapper" "<none: $reason>"
        Write-ProofLine "cargoRustcWrapperConfig" "<none: $reason>"
        return
    }

    # Use the same direct compiler policy with or without sccache on PATH.
    # Installing a temporary RUSTC_WRAPPER masks CARGO_BUILD_RUSTC_WRAPPER.
    Set-CodexRustDirectCompilerEnvironment
    $wrapper = $env:RUSTC_WRAPPER
    if ($null -eq $wrapper) {
        $wrapper = $env:CARGO_BUILD_RUSTC_WRAPPER
    }
    Write-ProofLine "rustcWrapper" $wrapper
}

function Restore-SccachePublishEnv {
    param(
        [hashtable]$Previous
    )

    foreach ($entry in $Previous.GetEnumerator()) {
        Set-ProcessEnvironmentVariable -Name $entry.Key -Value $entry.Value
    }
}

function Get-GitBuildCommit {
    param([string]$RepoRoot)

    $git = Get-Command git -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($null -eq $git) { return "unknown" }
    $probe = Invoke-CodexPublishProbe -Executable $git.Path -WorkingDirectory $RepoRoot -Arguments @("rev-parse", "--short=12", "HEAD")
    if ($probe.ExitCode -ne 0 -or [string]::IsNullOrWhiteSpace($probe.Stdout)) { return "unknown" }
    return $probe.Stdout.Trim()
}

function Get-GitBuildDirty {
    param([string]$RepoRoot)

    $git = Get-Command git -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($null -eq $git) { return "unknown" }
    $result = Invoke-GitNulDelimitedList -GitPath $git.Path -RepoRoot $RepoRoot `
        -Arguments (@("status", "--porcelain=v1", "-z", "-uall", "--") + $script:LocalPublishBuildInputPathspec)
    if ($result.ExitCode -ne 0) { return "unknown" }
    if ($result.Records.Count -gt 0) { return "true" }
    return "false"
}

function Get-ReproducibleBuildTimestamp {
    param([string]$RepoRoot)

    if ($env:SOURCE_DATE_EPOCH -cmatch "^[0-9]+$") {
        return [DateTimeOffset]::FromUnixTimeSeconds([long]$env:SOURCE_DATE_EPOCH).UtcDateTime.ToString("o")
    }
    $git = Get-Command git -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($null -ne $git) {
        $probe = Invoke-CodexPublishProbe -Executable $git.Path -WorkingDirectory $RepoRoot -Arguments @("show", "-s", "--format=%cI", "HEAD")
        if ($probe.ExitCode -eq 0 -and $probe.Stdout.Trim() -cmatch '^[^\r\n]+$') {
            return [DateTimeOffset]::Parse(
                $probe.Stdout.Trim(),
                [Globalization.CultureInfo]::InvariantCulture,
                [Globalization.DateTimeStyles]::RoundtripKind
            ).UtcDateTime.ToString("o")
        }
    }
    return [DateTimeOffset]::FromUnixTimeSeconds(0).UtcDateTime.ToString("o")
}

function Enable-BuildMetadataForPublish {
    param(
        [string]$RepoRoot,
        [string]$Profile,
        [hashtable]$Previous
    )

    foreach ($name in @(
            "CODEX_BUILD_COMMIT",
            "CODEX_BUILD_DIRTY",
            "CODEX_BUILD_PROFILE",
            "CODEX_BUILD_TIMESTAMP"
        )) {
        $Previous[$name] = [System.Environment]::GetEnvironmentVariable($name, "Process")
    }

    Set-ProcessEnvironmentVariable -Name "CODEX_BUILD_COMMIT" -Value (Get-GitBuildCommit -RepoRoot $RepoRoot)
    Set-ProcessEnvironmentVariable -Name "CODEX_BUILD_DIRTY" -Value (Get-GitBuildDirty -RepoRoot $RepoRoot)
    Set-ProcessEnvironmentVariable -Name "CODEX_BUILD_PROFILE" -Value $Profile
    Set-ProcessEnvironmentVariable -Name "CODEX_BUILD_TIMESTAMP" -Value (Get-ReproducibleBuildTimestamp -RepoRoot $RepoRoot)

    Write-ProofLine "buildMetadataCommit" $env:CODEX_BUILD_COMMIT
    Write-ProofLine "buildMetadataDirty" $env:CODEX_BUILD_DIRTY
    Write-ProofLine "buildMetadataProfile" $env:CODEX_BUILD_PROFILE
    Write-ProofLine "buildMetadataTimestamp" $env:CODEX_BUILD_TIMESTAMP
}

function Restore-BuildMetadataForPublish {
    param(
        [hashtable]$Previous
    )

    foreach ($entry in $Previous.GetEnumerator()) {
        Set-ProcessEnvironmentVariable -Name $entry.Key -Value $entry.Value
    }
}

function Get-CargoLockPackageVersion {
    param(
        [string]$RepoRoot,
        [string]$PackageName
    )

    $cargoLock = Join-Path $RepoRoot "codex-rs\Cargo.lock"
    if (-not (Test-Path -LiteralPath $cargoLock -PathType Leaf)) {
        return $null
    }

    $versions = [System.Collections.Generic.List[string]]::new()
    $currentName = $null
    $currentVersion = $null

    foreach ($line in [System.IO.File]::ReadLines($cargoLock)) {
        if ($line -eq "[[package]]") {
            if ($currentName -eq $PackageName -and -not [string]::IsNullOrWhiteSpace($currentVersion)) {
                $versions.Add($currentVersion)
            }
            $currentName = $null
            $currentVersion = $null
            continue
        }

        if ($line -match '^name = "([^"]+)"$') {
            $currentName = $matches[1]
            continue
        }

        if ($line -match '^version = "([^"]+)"$') {
            $currentVersion = $matches[1]
            continue
        }
    }

    if ($currentName -eq $PackageName -and -not [string]::IsNullOrWhiteSpace($currentVersion)) {
        $versions.Add($currentVersion)
    }

    $uniqueVersions = @($versions | Select-Object -Unique)
    if ($uniqueVersions.Count -eq 0) {
        return $null
    }

    if ($uniqueVersions.Count -ne 1) {
        throw "Expected exactly one resolved $PackageName package version in $cargoLock; found: $($uniqueVersions -join ', ')"
    }

    return $uniqueVersions[0]
}

function Get-WindowsRustyV8Target {
    try {
        $probe = Invoke-CodexPublishProbe -Executable (Get-LocalPublishCompilerPath) -Arguments @("-Vv")
        $rustcVersion = $probe.Stdout -split "\r?\n"
        if ($probe.ExitCode -eq 0) {
            foreach ($line in $rustcVersion) {
                if ($line -match '^host:\s*(\S+)\s*$') {
                    $rustHost = $matches[1]
                    if ($rustHost -in @("x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc")) {
                        return $rustHost
                    }
                    break
                }
            }
        }
    }
    catch {
        if ($_.Exception.GetBaseException().GetType().FullName -eq "CodexPublisher.UnconfirmedProbeCleanup") { throw }
        # Fall through to the architecture of the process that will launch Cargo.
    }

    $architecture = $null
    if ([string]::IsNullOrWhiteSpace($architecture)) {
        try {
            $architecture = [System.Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture.ToString()
        }
        catch {
            $architecture = $null
        }
    }
    if ([string]::IsNullOrWhiteSpace($architecture)) {
        $architecture = [System.Environment]::GetEnvironmentVariable("PROCESSOR_ARCHITECTURE")
    }

    switch ($architecture) {
        "AMD64" { return "x86_64-pc-windows-msvc" }
        "X64" { return "x86_64-pc-windows-msvc" }
        "ARM64" { return "aarch64-pc-windows-msvc" }
        default { return $null }
    }
}

function ConvertTo-RustyV8CacheFileName {
    param(
        [string]$Url
    )

    return $Url -replace "[^A-Za-z0-9]", "_"
}

function Test-TruthyEnvValue {
    param(
        [AllowNull()]
        [string]$Value
    )

    return $Value -in @("1", "true", "TRUE", "True", "yes", "YES", "Yes")
}

function Get-RustyV8ExpectedChecksum {
    param(
        [string]$RepoRoot,
        [string]$Version,
        [string]$ArchiveName
    )

    $checksumFileName = "rusty_v8_$($Version -replace '\.', '_').sha256"
    $checksumPath = Join-Path $RepoRoot (Join-Path "third_party\v8" $checksumFileName)
    if (-not (Test-Path -LiteralPath $checksumPath -PathType Leaf)) {
        throw "Rusty V8 v$Version requires the checksum manifest $checksumPath for $ArchiveName."
    }

    $archiveNamePattern = [regex]::Escape($ArchiveName)
    foreach ($line in [System.IO.File]::ReadLines($checksumPath)) {
        if ($line -match "^\s*([a-fA-F0-9]{64})\s+\*?$archiveNamePattern\s*$") {
            return $matches[1].ToLowerInvariant()
        }
    }

    throw "Rusty V8 v$Version requires a valid SHA-256 entry for $ArchiveName in $checksumPath."
}

function Assert-RustyV8ArchiveChecksum {
    param(
        [string]$Path,
        [string]$ExpectedChecksum
    )

    $actualChecksum = Get-FileSha256 -Path $Path
    Write-ProofLine "v8ArchiveChecksum" $actualChecksum
    if ($actualChecksum -ne $ExpectedChecksum) {
        Write-ProofLine "v8ArchiveChecksumStatus" "mismatch"
        throw "Rusty V8 archive checksum mismatch for $Path. Expected $ExpectedChecksum but found $actualChecksum."
    }

    Write-ProofLine "v8ArchiveChecksumStatus" "ok"
}

function Get-RustyV8ArchiveCacheInfo {
    param([string]$RepoRoot, [string]$Version, [string]$Target)

    if ([string]::IsNullOrWhiteSpace($Version)) {
        $Version = Get-CargoLockPackageVersion -RepoRoot $RepoRoot -PackageName "v8"
    }
    if ([string]::IsNullOrWhiteSpace($Target)) { $Target = Get-WindowsRustyV8Target }
    if ([string]::IsNullOrWhiteSpace($Version) -or [string]::IsNullOrWhiteSpace($Target)) { return $null }

    # Windows always uses release prebuilts. Resolve relative CARGO_HOME from
    # the Cargo working directory, not the shell invoking the publisher.
    $archiveName = "rusty_v8_release_$Target.lib.gz"
    $archiveUrl = "https://github.com/denoland/rusty_v8/releases/download/v$Version/$archiveName"
    $cargoHome = if (-not [string]::IsNullOrWhiteSpace($env:CARGO_HOME)) {
        $locator = if ([IO.Path]::IsPathRooted($env:CARGO_HOME)) { $env:CARGO_HOME } else { Join-Path (Join-Path $RepoRoot 'codex-rs') $env:CARGO_HOME }
        [IO.Path]::GetFullPath($locator)
    }
    elseif (-not [string]::IsNullOrWhiteSpace($env:USERPROFILE)) {
        Join-Path $env:USERPROFILE ".cargo"
    }
    else { return $null }
    $cacheRoot = Join-Path $cargoHome ".rusty_v8"
    $cachePath = Join-Path $cacheRoot (ConvertTo-RustyV8CacheFileName -Url $archiveUrl)
    $shortCachePath = Join-Path $cacheRoot (ConvertTo-RustyV8CacheFileName -Url "v$Version/$archiveName")
    if (Test-Path -LiteralPath $shortCachePath -PathType Leaf) { $cachePath = $shortCachePath }
    $expectedChecksum = Get-RustyV8ExpectedChecksum -RepoRoot $RepoRoot -Version $Version -ArchiveName $archiveName
    $pinnedCachePath = Join-Path $cacheRoot "codex-$Version-$Target-$expectedChecksum.lib.gz"
    # If a legacy cache slot is occupied by other bytes, an explicit seed can
    # publish a content-addressed sibling without changing what a reader opened.
    $selectedSha256 = $null
    try {
        if ((Get-FileSha256 -Path $pinnedCachePath) -ceq $expectedChecksum) {
            $cachePath = $pinnedCachePath
            $selectedSha256 = $expectedChecksum
        }
    }
    catch [IO.IOException] { }
    catch [UnauthorizedAccessException] { }
    return [pscustomobject]@{
        Path = [IO.Path]::GetFullPath($cachePath); Name = $archiveName; Url = $archiveUrl; Version = $Version
        ExpectedChecksum = $expectedChecksum; PinnedPath = $pinnedCachePath; SelectedSha256 = $selectedSha256
    }
}

function Set-RustyV8ArchiveSeedSelection {
    param([object]$Cache, [string]$SourcePath, [hashtable]$Selection)

    $checksum = $Cache.ExpectedChecksum
    $cacheRoot = [IO.Path]::GetDirectoryName($Cache.Path)
    [void][IO.Directory]::CreateDirectory($cacheRoot)
    $stagedPath = Join-Path $cacheRoot "codex-seed-$([Guid]::NewGuid().ToString('N')).lib.gz"
    $ownsStagedPath = $false
    try {
        $destination = [IO.File]::Open($stagedPath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
        $ownsStagedPath = $true
        try {
            $source = [IO.File]::OpenRead($SourcePath)
            try { $source.CopyTo($destination) }
            finally { $source.Dispose() }
            $destination.Flush($true)
        }
        finally { $destination.Dispose() }
        Assert-RustyV8ArchiveChecksum -Path $stagedPath -ExpectedChecksum $checksum

        # Move is a same-directory, no-overwrite rename. An overlapping seeder
        # may win; consume its file only after checking it against the same pin.
        foreach ($candidate in @($Cache.Path, $Cache.PinnedPath) | Select-Object -Unique) {
            if (-not [IO.File]::Exists($candidate)) {
                try {
                    [IO.File]::Move($stagedPath, $candidate)
                    $ownsStagedPath = $false
                    $Selection.Path = $candidate
                    return
                }
                catch [IO.IOException] {
                    # Occupied, or the shared name cannot be installed safely.
                    # Neither case permits replacing a file another build can read.
                }
                catch [UnauthorizedAccessException] {
                    # Keep the already verified private input if the slot is protected.
                }
            }
            try {
                if ((Get-FileSha256 -Path $candidate) -ceq $checksum) {
                    $Selection.Path = $candidate
                    return
                }
            }
            catch [IO.IOException] { }
            catch [UnauthorizedAccessException] { }
        }

        $Selection.Path = $stagedPath
        $Selection.CleanupPath = $stagedPath
        $ownsStagedPath = $false
    }
    finally {
        if ($ownsStagedPath) { [IO.File]::Delete($stagedPath) }
    }
}

function Assert-RustyV8ArchiveReadyForPublish {
    param(
        [string]$RepoRoot,
        [string]$Profile,
        [switch]$DryRun,
        [switch]$AllowDownload,
        [AllowNull()]
        [string]$ArchivePath,
        [hashtable]$Selection = @{}
    )

    $v8Version = Get-CargoLockPackageVersion -RepoRoot $RepoRoot -PackageName "v8"
    if ([string]::IsNullOrWhiteSpace($v8Version)) {
        return
    }

    $target = Get-LocalPublishBuildTarget -RepoRoot $RepoRoot -Profile $Profile
    if (-not $target) {
        Push-Location -LiteralPath (Join-Path $RepoRoot "codex-rs")
        try { $target = Get-WindowsRustyV8Target }
        finally { Pop-Location }
    }
    if ([string]::IsNullOrWhiteSpace($target)) {
        Write-ProofLine "v8ArchiveStatus" "<skipped: unsupported Windows architecture>"
        return
    }

    if (Test-TruthyEnvValue -Value $env:V8_FROM_SOURCE) {
        if (-not [string]::IsNullOrWhiteSpace($ArchivePath)) {
            throw '-RustyV8Archive conflicts with V8_FROM_SOURCE. Select one native input mode.'
        }
        Write-ProofLine "v8ArchiveStatus" "<skipped: V8_FROM_SOURCE set>"
        return
    }

    if ((Test-TruthyEnvValue -Value $env:RUSTY_V8_SKIP_DOWNLOAD) -and -not $DryRun) {
        throw 'RUSTY_V8_SKIP_DOWNLOAD is analysis-only and cannot prove a publish build. Unset it before publishing.'
    }
    $cache = Get-RustyV8ArchiveCacheInfo -RepoRoot $RepoRoot -Version $v8Version -Target $target
    if ($null -eq $cache) {
        Write-ProofLine "v8ArchiveStatus" "<skipped: neither CARGO_HOME nor USERPROFILE is set>"
        if (-not $DryRun) {
            throw 'Cannot select a verified Rusty V8 archive without CARGO_HOME or USERPROFILE.'
        }
        return
    }

    $cachePath = $cache.Path
    $archiveName = $cache.Name
    $archiveUrl = $cache.Url
    Write-ProofLine "v8ArchiveVersion" $v8Version
    Write-ProofLine "v8ArchiveUrl" $archiveUrl
    Write-ProofLine "v8ArchiveCachePath" $cachePath
    $expectedChecksum = $cache.ExpectedChecksum

    if (-not [string]::IsNullOrWhiteSpace($ArchivePath)) {
        # CLI selection wins over inherited archive and mirror selectors. The
        # child receives this checked file and digest, not merely a cache hint.
        $resolvedArchivePath = [System.IO.Path]::GetFullPath($ArchivePath)
        Write-ProofLine "v8ArchiveInput" $resolvedArchivePath
        if (-not (Test-Path -LiteralPath $resolvedArchivePath -PathType Leaf)) {
            Write-ProofLine "v8ArchiveStatus" "input-missing"
            if (-not $DryRun) {
                throw "Rusty V8 archive input does not exist: $resolvedArchivePath"
            }
            return
        }

        Assert-RustyV8ArchiveChecksum -Path $resolvedArchivePath -ExpectedChecksum $expectedChecksum
        $cacheMatches = $resolvedArchivePath -ieq $cachePath
        if (-not $cacheMatches) {
            try { $cacheMatches = (Get-FileSha256 -Path $cachePath) -ceq $expectedChecksum }
            catch [IO.IOException] { }
            catch [UnauthorizedAccessException] { }
        }
        if ($cacheMatches) {
            Write-ProofLine "v8ArchiveStatus" "cached"
            Write-ProofLine "v8ArchiveCacheAction" "reused $cachePath"
            $Selection.Path = $cachePath
        }
        elseif ($DryRun) {
            Write-ProofLine "v8ArchiveStatus" "input-present"
            Write-ProofLine "v8ArchiveCacheAction" "would seed from $resolvedArchivePath"
            return
        }
        else {
            Set-RustyV8ArchiveSeedSelection -Cache $cache -SourcePath $resolvedArchivePath -Selection $Selection
            Write-ProofLine "v8ArchiveStatus" $(if ($Selection.CleanupPath) { "private verified input" } else { "cached" })
            Write-ProofLine "v8ArchiveCacheAction" "selected $($Selection.Path) from $resolvedArchivePath"
        }
        $Selection.Sha256 = $expectedChecksum
        return
    }

    if (-not [string]::IsNullOrWhiteSpace($env:RUSTY_V8_ARCHIVE)) {
        $overrideLocator = if ([IO.Path]::IsPathRooted($env:RUSTY_V8_ARCHIVE)) { $env:RUSTY_V8_ARCHIVE } else { Join-Path (Join-Path $RepoRoot 'codex-rs') $env:RUSTY_V8_ARCHIVE }
        $archiveOverride = [System.IO.Path]::GetFullPath($overrideLocator)
        Write-ProofLine "v8ArchiveOverride" $archiveOverride
        if (Test-Path -LiteralPath $archiveOverride -PathType Leaf) {
            Assert-RustyV8ArchiveChecksum -Path $archiveOverride -ExpectedChecksum $expectedChecksum
            Write-ProofLine "v8ArchiveStatus" "override-present"
            $Selection.Path = $archiveOverride
            $Selection.Sha256 = $expectedChecksum
            return
        }

        Write-ProofLine "v8ArchiveStatus" "override-missing"
        if (-not $DryRun) {
            throw "RUSTY_V8_ARCHIVE is set, but the file does not exist: $archiveOverride"
        }
        return
    }

    if (Test-Path -LiteralPath $cachePath -PathType Leaf) {
        Assert-RustyV8ArchiveChecksum -Path $cachePath -ExpectedChecksum $expectedChecksum
        Write-ProofLine "v8ArchiveStatus" "cached"
        $Selection.Path = $cachePath
        $Selection.Sha256 = $expectedChecksum
        return
    }

    if (-not [string]::IsNullOrWhiteSpace($env:RUSTY_V8_MIRROR)) {
        Write-ProofLine "v8ArchiveStatus" "missing: delegated to RUSTY_V8_MIRROR"
        Write-ProofLine "v8ArchiveMirror" $env:RUSTY_V8_MIRROR
        $Selection.Sha256 = $expectedChecksum
        return
    }

    if ($AllowDownload) {
        Write-ProofLine "v8ArchiveStatus" "missing: download allowed"
        $Selection.Sha256 = $expectedChecksum
        return
    }

    Write-ProofLine "v8ArchiveStatus" "missing"
    Write-ProofLine "v8ArchiveRemedy" "Place $archiveName at $cachePath, pass -RustyV8Archive with a local copy, set RUSTY_V8_ARCHIVE, or rerun with -AllowRustyV8Download when GitHub is reachable."

    if (-not $DryRun) {
        throw "Rusty V8 archive is missing for v$v8Version ($target). This publish path will not try GitHub by default; cache $archiveName locally or rerun with -AllowRustyV8Download."
    }
}

function Format-CargoCommandForProof {
    param(
        [string[]]$CommandArgs
    )

    return ($CommandArgs | ForEach-Object {
            if ($_ -match '\s') {
                "`"$_`""
            }
            else {
                $_
            }
        }) -join " "
}

function Invoke-CargoForPublish {
    param(
        [string]$RepoRoot,
        [string[]]$CommandArgs,
        [string]$FailureDescription,
        [hashtable]$Observation
    )

    $processOwner = Join-Path $RepoRoot "scripts\common\process_owner.py"
    $python = (Get-Command python -CommandType Application -ErrorAction Stop | Select-Object -First 1).Source
    $argvPath = [IO.Path]::GetTempFileName()
    # Windows PowerShell 5.1 promotes redirected native stderr to terminating
    # errors under Stop. Cargo writes normal progress to stderr, so enforce the
    # native exit code explicitly while allowing that progress stream through.
    $oldErrorActionPreference = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    $exitCode = 1
    try {
        # Pass literal Cargo argv, including embedded quotes, through the
        # shared process owner without a PowerShell argument round-trip.
        $argvJson = ConvertTo-Json -InputObject @($CommandArgs) -Compress
        [IO.File]::WriteAllText($argvPath, $argvJson, [Text.UTF8Encoding]::new($false))
        & $python -B $processOwner --parent-pid $PID --command-json $argvPath | ForEach-Object {
            if ($_ -notlike '{"reason":*') { Write-Output $_; return }
            $message = $_ | ConvertFrom-Json
            if ($message.reason -ne "compiler-artifact" -or -not $message.executable) { return }
            $name = [IO.Path]::GetFileName([string]$message.executable)
            if ($name -in @("codex.exe", "codex-code-mode-host.exe", "rg.exe")) {
                $Observation.Artifacts[$name] = [ordered]@{
                    package = $message.package_id; executable = $message.executable
                    profile = $message.profile; features = $message.features; fresh = $message.fresh
                }
            }
        }
        $exitCode = $LASTEXITCODE
    }
    finally {
        $ErrorActionPreference = $oldErrorActionPreference
        [IO.File]::Delete($argvPath)
    }
    if ($exitCode -ne 0) {
        throw "$FailureDescription failed with exit code $exitCode."
    }
}

function Get-LocalPublishCargoConfigLines {
    param([string]$Profile, [bool]$DisableSccache, [object]$Pgo)

    $lines = [System.Collections.Generic.List[string]]::new()
    if ($DisableSccache) {
        $lines.Add("[build]")
        $lines.Add("rustc-wrapper = `"`"")
        $lines.Add("rustc-workspace-wrapper = `"`"")
    }
    if ($Profile -in @("rebuild", "release", "pgo")) {
        # Cargo appends these to the shared stack/static-CRT/native-CPU flags.
        # Scope MSVC linker syntax to Windows MSVC, not GNU or other platforms.
        $lines.Add("[target.'cfg(all(windows, target_env = `"msvc`"))']")
        $lines.Add('rustflags = ["-C", "link-arg=/OPT:REF", "-C", "link-arg=/OPT:ICF"]')
    }
    if ($null -ne $Pgo) {
        # A TOML array preserves profile paths containing spaces. Both passes
        # retain the same linker optimizations and shared target flags.
        $flag = "profile-$($Pgo.mode)=$($Pgo.path)" | ConvertTo-Json -Compress
        $lines.Add("[target.$($Pgo.target)]")
        $lines.Add("rustflags = [`"-C`", $flag]")
    }
    return $lines.ToArray()
}

function Get-LocalPublishCargoObservation {
    param([string]$RepoRoot, [string]$CodexRs, [string]$Profile, [object]$Pgo,
        [string]$ConfigPath, [string[]]$ConfigLines, [string[]]$CommandArgs, [string]$TargetDir)

    # Capture only selected compile inputs, never general Cargo env/config
    # values (which may include registry credentials).
    $environment = [ordered]@{}
    foreach ($entry in (Get-ChildItem Env: | Sort-Object Name)) {
        if ($entry.Name -match '^(CARGO_PROFILE_.+|CARGO_TARGET_.+_(LINKER|RUSTFLAGS)|CARGO_BUILD_(RUST.*|TARGET)|RUSTC(_BOOTSTRAP|_WRAPPER|_WORKSPACE_WRAPPER)?|RUSTUP_(TOOLCHAIN|HOME)|CARGO_HOME|CARGO_INCREMENTAL|CARGO_ENCODED_RUSTFLAGS|RUSTFLAGS|CODEX_BUILD_(COMMIT|DIRTY|PROFILE|TIMESTAMP)|CODEX_RELEASE_VERSION|SOURCE_DATE_EPOCH|RUSTY_V8_ARCHIVE_SHA256)$') {
            $environment[$entry.Name] = $entry.Value
        }
    }
    $configs = [ordered]@{}
    $directories = @()
    for ($directory = $CodexRs; $directory; $directory = [IO.Path]::GetDirectoryName($directory)) {
        $directories += $directory
    }
    foreach ($path in (Get-LocalPublishCargoConfigPaths -CodexRs $CodexRs)) {
        Add-LocalPublishCargoConfigFingerprint -Path $path -Configs $configs -Optional
    }
    foreach ($key in @($configs.Keys)) {
        if ($configs[$key] -ceq "<missing>") { $configs.Remove($key) }
    }
    foreach ($directory in $directories) {
        foreach ($name in @("rust-toolchain", "rust-toolchain.toml")) {
            $path = Join-Path $directory $name
            if (Test-Path -LiteralPath $path -PathType Leaf) { $configs[$path] = Get-FileSha256 -Path $path }
        }
    }
    if ($ConfigPath) {
        Add-LocalPublishCargoConfigFingerprint -Path $ConfigPath -Configs $configs
    }
    $compiler = Get-LocalPublishCompilerPath
    $oldErrorActionPreference = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        $rustcProbe = Invoke-CodexPublishProbe -Executable $compiler -Arguments @("-Vv")
        $rustc = $rustcProbe.Stdout.Trim()
        if ($rustcProbe.ExitCode -ne 0 -or -not $rustc) { throw "Could not identify the local publish compiler: $compiler" }
        $cargoProbe = Invoke-CodexPublishProbe -Executable $CommandArgs[0] -Arguments @("--version", "--verbose")
        $cargoVersion = $cargoProbe.Stdout.Trim()
        if ($cargoProbe.ExitCode -ne 0 -or -not $cargoVersion) { throw "Could not identify the local publish Cargo." }
        $linkers = [ordered]@{}
        $explicitTarget = Get-LocalPublishBuildTarget -RepoRoot $RepoRoot -Profile $Profile
        $compilerHost = if ($rustc -match '(?m)^host: (\S+)') { $Matches[1] }
        $target = if ($explicitTarget) { $explicitTarget } else { $compilerHost }
        foreach ($triple in @($target, $compilerHost) | Select-Object -Unique) {
            if (-not $triple) { continue }
            $name = "CARGO_TARGET_$($triple.Replace('-', '_').ToUpperInvariant())_LINKER"
            if (-not $environment[$name]) { continue }
            $selected = Get-LocalPublishToolFileIdentity -Command $environment[$name]
            if ($triple -eq $target -and $selected["path"]) {
                $probe = Invoke-CodexPublishProbe -Executable $selected.path -Arguments @("--version")
                $selected["version"] = if ($probe.ExitCode -eq 0) { $probe.Stdout.Trim() }
            }
            $linkers[$name] = $selected
        }
    }
    finally { $ErrorActionPreference = $oldErrorActionPreference }

    $options = @("--profile", $Profile)
    if ($explicitTarget) { $options += @("--target", $explicitTarget) }
    # The command preserves the exact temporary path; compare profiles by
    # the effective options and the separate digest of each --config input.
    return @{
        Command = $CommandArgs
        TargetDir = $TargetDir
        Rustc = $rustc
        Artifacts = [ordered]@{}
        Context = [ordered]@{
            sourceRoot = $RepoRoot; workingDirectory = $CodexRs
            selectedManifest = (Join-Path $CodexRs "Cargo.toml")
            packages = @("codex-cli", "codex-code-mode-host"); options = $options
            environment = $environment; configs = $configs
            toolchainSelection = @{
                cargo = $cargoVersion; rustcProbe = $compiler; rustc = $rustc; linkers = $linkers
            }
            cargoBuildConfig = @{ publisherOverlay = $ConfigLines; pgo = $Pgo }
        }
    }
}

function Invoke-CodexBuild {
    param(
        [string]$RepoRoot,
        [string]$Profile,
        [ref]$BuildObservation,
        [switch]$DryRun
    )

    # Cargo lets either variable, even when empty, replace every target rustflags
    # table, which would publish binaries without the 8 MiB stack and static CRT
    # that codex-rs/.cargo/config.toml supplies. The per-target form joins them.
    foreach ($name in @("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS")) {
        if ($null -ne [System.Environment]::GetEnvironmentVariable($name, "Process")) {
            throw "$name is set and would replace the target rustflags in codex-rs/.cargo/config.toml (8 MiB stack, static CRT). Unset it; add flags with CARGO_TARGET_<TRIPLE>_RUSTFLAGS, which Cargo joins with them."
        }
    }
    $pgo = Get-LocalPublishPgoConfiguration -RepoRoot $RepoRoot -Profile $Profile `
        -GenerateDirectory $PgoGenerateDirectory -ProfileData $PgoProfileData
    $explicitTarget = Get-LocalPublishBuildTarget -RepoRoot $RepoRoot -Profile $Profile
    if ($DryRun) {
        # Live builds check the complete config graph in the prebuild snapshot.
        $configs = [ordered]@{}
        foreach ($path in (Get-LocalPublishCargoConfigPaths -CodexRs (Join-Path $RepoRoot "codex-rs"))) {
            Add-LocalPublishCargoConfigFingerprint -Path $path -Configs $configs -Optional -VerifySelection
        }
    }
    $cargoConfigArgs = @()
    $publishCargoConfigPath = $null
    $effectiveNoSccache = [bool]$NoSccache -or $null -ne $pgo
    $cargoConfigLines = @(Get-LocalPublishCargoConfigLines -Profile $Profile -DisableSccache $effectiveNoSccache -Pgo $pgo)
    if ($Profile -eq "release") {
        Write-ProofLine "releaseProfile" "release defaults: opt-level=3, debug=0, thin LTO, codegen-units=1, runtime-dependency-codegen-units=1, build-dependencies=Cargo defaults, incremental=false"
    }
    if ($Profile -eq "rebuild") {
        Write-ProofLine "rebuildProfile" "rebuild defaults: inherits release, LTO off, codegen-units=16"
    }
    if ($Profile -in @("rebuild", "release", "pgo")) {
        Write-ProofLine "linkerOptimization" "Windows MSVC: /OPT:REF, /OPT:ICF"
    }
    $selectedV8Archive = @{ Path = $null; Sha256 = $null; CleanupPath = $null }
    try {
        if ($cargoConfigLines.Count -gt 0) {
            if ($DryRun) {
                $cargoConfigArgs = @("--config", "<temporary publish cargo config>")
            }
            else {
                $publishCargoConfigPath = [System.IO.Path]::GetTempFileName()
                [System.IO.File]::WriteAllText($publishCargoConfigPath, ([string]::Join("`n", $cargoConfigLines) + "`n"))
                $cargoConfigArgs = @("--config", $publishCargoConfigPath)
            }
        }
        $publishPackages = @("-p", "codex-cli", "-p", "codex-code-mode-host")
        # The V8 archive is selected from Cargo.lock; Cargo must use that same resolve.
        $buildArgs = $cargoConfigArgs + @("build", "--locked") + $publishPackages + @("--profile", $Profile, "--message-format=json-render-diagnostics")
        if ($explicitTarget) { $buildArgs += @("--target", $explicitTarget) }

        $codexRs = Join-Path $RepoRoot "codex-rs"
        $buildName = Get-LocalPublishBuildName -Profile $Profile
        $publishTargetDir = Join-Path $codexRs "target\publish-$buildName"
        Push-Location -LiteralPath $codexRs
        try { $cargoPath = Get-CodexRustCargoPath }
        finally { Pop-Location }
        if (-not $cargoPath) {
            if (-not $DryRun) { throw "No Cargo executable found: KD4 Cargo is not installed and Cargo is not on PATH." }
            $cargoPath = "cargo"
        }
        $buildCommandArgs = @(Add-CargoTargetDirArgument -CommandArgs (@($cargoPath) + $buildArgs) -TargetDir $publishTargetDir)
        $buildCommand = Format-CargoCommandForProof -CommandArgs $buildCommandArgs

        # Keep the vendored workspace's release output inside this build lease,
        # separate from KD4's profiles. Only KD4 consumes PGO data.
        $rgManifest = Join-Path $RepoRoot "third_party\ripgrep\Cargo.toml"
        $rgTargetDir = Join-Path $publishTargetDir "ripgrep"
        $rgConfigArgs = $cargoConfigArgs
        if ($null -ne $pgo) {
            $rgConfigArgs = @("--config", 'build.rustc-wrapper=""', "--config", 'build.rustc-workspace-wrapper=""')
        }
        $rgArgs = @($cargoPath) + $rgConfigArgs + @("build", "--locked", "--manifest-path", $rgManifest,
            "--bin", "rg", "--release", "--message-format=json-render-diagnostics")
        $rgOutputDir = $rgTargetDir
        if ($explicitTarget) {
            $rgArgs += @("--target", $explicitTarget)
            $rgOutputDir = Join-Path $rgOutputDir $explicitTarget
        }
        $rgArgs = @(Add-CargoTargetDirArgument -CommandArgs $rgArgs -TargetDir $rgTargetDir)
        $rgOutput = Join-Path $rgOutputDir "release\rg.exe"
        $rgInstalled = Get-BuiltRipgrepPath -RepoRoot $RepoRoot -Profile $Profile
        Write-ProofLine "ripgrepBuildCommand" (Format-CargoCommandForProof -CommandArgs $rgArgs)
        Assert-RustyV8ArchiveReadyForPublish `
            -RepoRoot $RepoRoot `
            -Profile $Profile `
            -DryRun:$DryRun `
            -AllowDownload:$AllowRustyV8Download `
            -ArchivePath $RustyV8Archive `
            -Selection $selectedV8Archive
        if ($DryRun) {
            Write-ProofLine "buildCommand" "$buildCommand (not run)"
            return
        }

        # Cargo re-links up-to-date outputs from deps even when nothing recompiles,
        # so clearing them lets the build stamp bind only files this run produced at
        # the paths publish reads.
        foreach ($builtArtifact in @(
                (Get-BuiltCodexPath -RepoRoot $RepoRoot -Profile $Profile),
                $rgOutput, $rgInstalled,
                (Get-BuiltCodeModeHostPath -RepoRoot $RepoRoot -Profile $Profile)
            )) {
            if (Test-Path -LiteralPath $builtArtifact -PathType Leaf) {
                Remove-Item -LiteralPath $builtArtifact -Force
            }
        }

        $previousSccacheEnv = @{
            SCCACHE_BASEDIRS = $env:SCCACHE_BASEDIRS
            SCCACHE_CACHE_SIZE = $env:SCCACHE_CACHE_SIZE
            RUSTC_WRAPPER = $env:RUSTC_WRAPPER
            CARGO_BUILD_RUSTC_WRAPPER = $env:CARGO_BUILD_RUSTC_WRAPPER
            RUSTC_WORKSPACE_WRAPPER = $env:RUSTC_WORKSPACE_WRAPPER
            CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER = $env:CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER
        }
        $previousTargetDir = $env:CARGO_TARGET_DIR
        $previousLinkerEnv = @{
            CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER = $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER
            CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_LINKER = $env:CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_LINKER
        }
        $previousBuildMetadataEnv = @{}
        $previousV8Env = @{
            RUSTY_V8_ARCHIVE = $env:RUSTY_V8_ARCHIVE
            RUSTY_V8_ARCHIVE_SHA256 = $env:RUSTY_V8_ARCHIVE_SHA256
        }
        $locationPushed = $false
        try {
            if ($null -ne $selectedV8Archive) {
                if (-not [string]::IsNullOrWhiteSpace($selectedV8Archive.Path)) {
                    Set-ProcessEnvironmentVariable -Name 'RUSTY_V8_ARCHIVE' -Value $selectedV8Archive.Path
                }
                if (-not [string]::IsNullOrWhiteSpace($selectedV8Archive.Sha256)) {
                    Set-ProcessEnvironmentVariable -Name 'RUSTY_V8_ARCHIVE_SHA256' -Value $selectedV8Archive.Sha256
                }
                Write-ProofLine 'v8ArchiveConsumedPath' $selectedV8Archive.Path
                Write-ProofLine 'v8ArchiveConsumedSha256' $selectedV8Archive.Sha256
            }
            Set-ProcessEnvironmentVariable -Name "CARGO_TARGET_DIR" -Value $null
            Write-ProofLine "staticMsvcCrt" "configured for all windows-msvc profiles via scripts/build/cargo-config.toml"
            Enable-BuildMetadataForPublish -RepoRoot $RepoRoot -Profile $Profile -Previous $previousBuildMetadataEnv
            Enable-SccacheForPublish -RepoRoot $RepoRoot -DisableSccache $effectiveNoSccache
            Set-CodexRustMsvcLinkerEnvironment
            Write-ProofLine "cargoTargetDir" $publishTargetDir
            Push-Location -LiteralPath $codexRs
            $locationPushed = $true
            $observation = Get-LocalPublishCargoObservation -RepoRoot $RepoRoot -CodexRs $codexRs -Profile $Profile -Pgo $pgo `
                -ConfigPath $publishCargoConfigPath -ConfigLines $cargoConfigLines -CommandArgs $buildCommandArgs -TargetDir $publishTargetDir
            $rgObservation = @{ Artifacts = [ordered]@{} }
            Invoke-CargoForPublish -RepoRoot $RepoRoot -CommandArgs $rgArgs -FailureDescription "vendored ripgrep build" -Observation $rgObservation
            if (-not $rgObservation.Artifacts.Contains("rg.exe") -or $rgObservation.Artifacts["rg.exe"].executable -ine $rgOutput) {
                throw "Cargo did not report the expected search helper: $rgOutput"
            }
            $rgHash = Get-CachedLocalPublishFileSha256 -Path $rgOutput -ForceRefresh
            if (-not (Test-Sha256Text $rgHash)) { throw "Could not bind search helper: $rgOutput" }
            $observation.Context.ripgrep = [ordered]@{ command = $rgArgs; installedPath = $rgInstalled }
            $observation.Artifacts["codex-rg.exe"] = $rgObservation.Artifacts["rg.exe"]
            $observation.Context.environment.KD4_BUNDLED_RG_SHA256 = $rgHash
            $previousRgHash = $env:KD4_BUNDLED_RG_SHA256
            try {
                Set-ProcessEnvironmentVariable -Name "KD4_BUNDLED_RG_SHA256" -Value $rgHash
                Invoke-CargoForPublish -RepoRoot $RepoRoot -CommandArgs $buildCommandArgs -FailureDescription "cargo build" -Observation $observation
            }
            finally {
                Set-ProcessEnvironmentVariable -Name "KD4_BUNDLED_RG_SHA256" -Value $previousRgHash
            }
            foreach ($path in $observation.Context.configs.Keys) {
                if ((Get-FileSha256 -Path $path) -cne $observation.Context.configs[$path]) {
                    throw "Cargo configuration changed during the local publish build; no build receipt was written: $path"
                }
            }
            foreach ($name in @("codex.exe", "codex-code-mode-host.exe")) {
                $expected = Join-Path (Get-LocalPublishArtifactDirectory -RepoRoot $RepoRoot -Profile $Profile) $name
                if (-not $observation.Artifacts.Contains($name) -or $observation.Artifacts[$name].executable -ine $expected) {
                    throw "Cargo did not report the expected publication artifact: $expected"
                }
            }
            [IO.File]::Copy($rgOutput, $rgInstalled, $false)
            $rgMachine = Get-PeMachine $rgInstalled
            if ($rgMachine -notin @(0x8664, 0xAA64) -or $rgMachine -ne (Get-PeMachine $observation.Artifacts["codex.exe"].executable)) {
                throw "Search helper architecture does not match the built KD4 CLI."
            }
            $BuildObservation.Value = $observation
        }
        finally {
            if ($locationPushed) { Pop-Location }
            Set-ProcessEnvironmentVariable -Name "CARGO_TARGET_DIR" -Value $previousTargetDir
            Restore-SccachePublishEnv -Previous $previousSccacheEnv
            Restore-BuildMetadataForPublish -Previous $previousBuildMetadataEnv
            foreach ($name in $previousV8Env.Keys) {
                Set-ProcessEnvironmentVariable -Name $name -Value $previousV8Env[$name]
            }
            foreach ($name in $previousLinkerEnv.Keys) {
                Set-ProcessEnvironmentVariable -Name $name -Value $previousLinkerEnv[$name]
            }
        }
    }
    finally {
        if ($selectedV8Archive.CleanupPath) {
            try { [IO.File]::Delete($selectedV8Archive.CleanupPath) }
            catch { Write-Warning "Could not remove private V8 seed $($selectedV8Archive.CleanupPath): $($_.Exception.Message)" }
        }
        if ($null -ne $publishCargoConfigPath) {
            Remove-Item -LiteralPath $publishCargoConfigPath -ErrorAction SilentlyContinue
        }
    }
}

# Atomic publish, rollback, backup, and mutex helpers.

function Write-CodexPublishTransactionJournal {
    param([object]$Transaction)

    $journalPath = [string]$Transaction.JournalPath
    $temporaryPath = "$journalPath.$([Guid]::NewGuid().ToString('N')).tmp"
    $replacementBackupPath = "$journalPath.$([Guid]::NewGuid().ToString('N')).replace.bak"
    New-Item -ItemType Directory -Path (Split-Path -Parent $journalPath) -Force | Out-Null
    try {
        $utf8WithoutBom = [Text.UTF8Encoding]::new($false)
        $bytes = $utf8WithoutBom.GetBytes(($Transaction | ConvertTo-Json -Depth 8))
        $stream = [IO.File]::Open($temporaryPath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
        try {
            $stream.Write($bytes, 0, $bytes.Length)
            $stream.Flush($true)
        }
        finally { $stream.Dispose() }
        if (Test-Path -LiteralPath $journalPath -PathType Leaf) {
            [IO.File]::Replace($temporaryPath, $journalPath, $replacementBackupPath, $false)
        }
        else {
            [IO.File]::Move($temporaryPath, $journalPath)
        }
    }
    finally {
        if (Test-Path -LiteralPath $temporaryPath -PathType Leaf) {
            Remove-Item -LiteralPath $temporaryPath -Force
        }
        if (Test-Path -LiteralPath $replacementBackupPath -PathType Leaf) {
            Remove-Item -LiteralPath $replacementBackupPath -Force
        }
    }
}

function Get-CodexRuntimeGeneration {
    param([string]$Root)

    $item = Get-Item -LiteralPath $Root -Force -ErrorAction SilentlyContinue
    if ($null -eq $item -and -not (Test-Path -LiteralPath $Root -ErrorAction Stop)) { return $null }
    if ($null -eq $item -or -not $item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "Cannot prove runtime directory generation: $Root"
    }
    # Compare the whole tree, including unmanaged carry-forward files and empty
    # directories. Never recurse through a link/junction or ignore unreadable bytes.
    $inventory = [System.Collections.Generic.List[string]]::new()
    $directories = [System.Collections.Generic.Stack[string]]::new()
    $directories.Push($item.FullName)
    $prefixLength = $item.FullName.TrimEnd('\').Length + 1
    while ($directories.Count -gt 0) {
        foreach ($member in Get-ChildItem -LiteralPath ($directories.Pop()) -Force -ErrorAction Stop) {
            if ($member.Attributes -band [IO.FileAttributes]::ReparsePoint) {
                throw "Cannot prove runtime generation containing a reparse point: $($member.FullName)"
            }
            $relative = $member.FullName.Substring($prefixLength)
            if ($member.PSIsContainer) {
                $inventory.Add("directory:${relative}")
                $directories.Push($member.FullName)
            }
            else {
                $hash = Get-VerifiedFileHashObservation -Path $member.FullName -Before $member
                if ($null -eq $hash) { throw "Runtime generation changed while hashing: $($member.FullName)" }
                $inventory.Add("file:$($hash.Sha256):${relative}")
            }
        }
    }
    $inventory.Sort([StringComparer]::Ordinal)
    return Get-TextSha256 -Value ($inventory -join "`n")
}

function Assert-CodexRuntimeGeneration {
    param([string]$Path, [AllowNull()][object]$Expected, [string]$JournalPath)

    if ((Get-CodexRuntimeGeneration -Root $Path) -cne $Expected) {
        throw "Runtime generation at $Path does not match this transaction. Contents and journal retained for manual reconciliation: $JournalPath"
    }
}

function Remove-CodexPartialExternalBackups {
    param([object]$Transaction)

    foreach ($backup in $Transaction.ExternalBackups) {
        $path = [string]$backup.Path
        # Only the transaction-specific unpublished name is disposable. An
        # atomically published, digest-verified backup is never recovery residue.
        if (-not [IO.Path]::IsPathRooted($path) -or $path -cne [IO.Path]::GetFullPath($path) -or
            [IO.Path]::GetFileName($path) -cnotmatch '^codex(?:-code-mode-host|-rg)?-[0-9]{8}T[0-9]{9}Z\.exe$' -or
            -not (Test-Sha256Text $backup.ExpectedSha256)) {
            throw "Invalid external backup ownership in $($Transaction.JournalPath): $path"
        }
        $partial = "$path.$($Transaction.TransactionId).partial"
        $item = Get-Item -LiteralPath $partial -Force -ErrorAction SilentlyContinue
        if ($null -ne $item) {
            if ($item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
                throw "Refusing to delete ambiguous external backup preparation: $partial"
            }
            Remove-Item -LiteralPath $partial -Force
        }
    }
}

function New-CodexRuntimeBundleTransaction {
    param(
        [string]$JournalPath,
        [string]$InstallDir,
        [object[]]$Entries,
        [AllowNull()]
        [object]$BuildReceipt,
        [ref]$BuildLease,
        [switch]$RoutingOnly
    )

    $installFullPath = [IO.Path]::GetFullPath($InstallDir).TrimEnd('\')
    $installParent = Split-Path -Parent $installFullPath
    $installLeaf = Split-Path -Leaf $installFullPath
    if ([string]::IsNullOrWhiteSpace($installParent) -or [string]::IsNullOrWhiteSpace($installLeaf)) {
        throw "Runtime bundle install directory must not be a filesystem root: $InstallDir"
    }
    $receiptTargetPath = Join-Path $installFullPath "build-receipt.json"
    if ($null -ne $BuildReceipt) {
        $Entries += [pscustomobject]@{
            Name = "buildReceipt"; SourcePath = $BuildReceipt.Path; ExpectedSha256 = $BuildReceipt.Sha256
            TargetPath = $receiptTargetPath; BackupPath = $null; HadPreviousTarget = $false; Changed = $true
        }
    }
    $transactionId = [Guid]::NewGuid().ToString("N")
    $stageRoot = Join-Path $installParent (".$installLeaf.bundle.$transactionId")
    $rollbackRoot = Join-Path $installParent (".$installLeaf.rollback.$transactionId")
    $transactionEntries = [System.Collections.Generic.List[object]]::new()
    $externalBackupEntries = [System.Collections.Generic.List[object]]::new()
    $previousGeneration = $null
    if (-not $RoutingOnly) {
        $previousGeneration = Get-CodexRuntimeGeneration -Root $installFullPath
    }
    $transaction = [pscustomobject]@{
        SchemaVersion = 2
        RoutingOnly = [bool]$RoutingOnly
        PreviousGeneration = $previousGeneration
        NewGeneration = $null
        ExternalBackups = @()
        TransactionId = $transactionId
        Phase = "Preparing"
        JournalPath = $JournalPath
        InstallDir = $installFullPath
        StageRoot = $stageRoot
        RollbackRoot = $rollbackRoot
        HadPreviousInstall = (Test-Path -LiteralPath $installFullPath -PathType Container)
        Entries = @()
    }
    # A routing-only transaction shares the same commit point but never
    # stages, deactivates, or removes the already current runtime bundle.
    if ($RoutingOnly) { $transaction.Phase = "Prepared" }
    # Persist ownership before creating any substantial preparation residue.
    Write-CodexPublishTransactionJournal -Transaction $transaction
    if ($RoutingOnly) { return $transaction }
    try {
        $installPrefix = $installFullPath + [IO.Path]::DirectorySeparatorChar
        $managedTargets = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
        $managedAncestors = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
        foreach ($entry in $Entries) {
            $targetFullPath = [IO.Path]::GetFullPath([string]$entry.TargetPath)
            if (-not $targetFullPath.StartsWith($installPrefix, [StringComparison]::OrdinalIgnoreCase)) {
                throw "Runtime bundle target is outside the install directory: $targetFullPath"
            }
            $null = $managedTargets.Add($targetFullPath)
            $ancestor = [IO.Path]::GetDirectoryName($targetFullPath)
            while ($ancestor.StartsWith($installPrefix, [StringComparison]::OrdinalIgnoreCase)) {
                $null = $managedAncestors.Add($ancestor)
                $ancestor = [IO.Path]::GetDirectoryName($ancestor)
            }
        }
        # Recurse only along managed ancestors. Copy every unmanaged branch with
        # the existing Copy-Item behavior, but never stage old bytes at an exact
        # managed target: every entry below is populated from verified sources.
        $copyCarryForward = {
            param([string]$SourceRoot, [string]$DestinationRoot)
            foreach ($item in Get-ChildItem -LiteralPath $SourceRoot -Force -ErrorAction Stop) {
                $sourcePath = [IO.Path]::GetFullPath($item.FullName)
                if ($managedTargets.Contains($sourcePath)) {
                    if ($item.PSIsContainer) {
                        throw "Runtime bundle file target is an existing directory: $sourcePath"
                    }
                    continue
                }
                # Never carry forward an old receipt into a changed runtime
                # bundle. An exact sidecar above is repopulated by staging.
                if (-not $item.PSIsContainer -and $sourcePath -ieq $receiptTargetPath) {
                    continue
                }
                if ($item.PSIsContainer -and $managedAncestors.Contains($sourcePath)) {
                    if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                        throw "Runtime bundle managed ancestor is a reparse point: $sourcePath"
                    }
                    Copy-Item -LiteralPath $sourcePath -Destination $DestinationRoot -Force -ErrorAction Stop
                    & $copyCarryForward $sourcePath (Join-Path $DestinationRoot $item.Name)
                }
                else {
                    Copy-Item -LiteralPath $sourcePath -Destination $DestinationRoot -Recurse -Force -ErrorAction Stop
                }
            }
        }
        if (Test-Path -LiteralPath $stageRoot) { throw "Runtime staging path is already occupied: $stageRoot" }
        New-Item -ItemType Directory -Path $stageRoot | Out-Null
        if (Test-Path -LiteralPath $installFullPath -PathType Container) {
            & $copyCarryForward $installFullPath $stageRoot
        }
        for ($index = 0; $index -lt $Entries.Count; $index += 1) {
            $entry = $Entries[$index]
            if (-not (Test-Path -LiteralPath $entry.SourcePath -PathType Leaf)) {
                throw "Cannot stage runtime bundle: source is missing: $($entry.SourcePath)"
            }
            $expectedSha256 = $entry.PSObject.Properties["ExpectedSha256"]
            if ($null -eq $expectedSha256 -or -not (Test-Sha256Text -Value $expectedSha256.Value)) {
                throw "Cannot stage runtime bundle: verified SHA-256 is missing or invalid for $($entry.Name)."
            }
            $targetFullPath = [IO.Path]::GetFullPath([string]$entry.TargetPath)
            $installPrefix = $installFullPath + [IO.Path]::DirectorySeparatorChar
            if (-not $targetFullPath.StartsWith($installPrefix, [StringComparison]::OrdinalIgnoreCase)) {
                throw "Runtime bundle target is outside the install directory: $targetFullPath"
            }
            $relativeTargetPath = $targetFullPath.Substring($installPrefix.Length)
            $stagedPath = Join-Path $stageRoot $relativeTargetPath
            New-Item -ItemType Directory -Path (Split-Path -Parent $stagedPath) -Force | Out-Null
            [IO.File]::Copy($entry.SourcePath, $stagedPath, $true)
            # Bind the copy to the bytes verified before staging, not to another
            # observation of a mutable source. Check unchanged entries too: they
            # are copied into the bundle and become visible during activation.
            if (-not [string]::Equals([string]$expectedSha256.Value, (Get-FileSha256 $stagedPath), [StringComparison]::OrdinalIgnoreCase)) {
                throw "Cannot stage runtime bundle: verified SHA-256 mismatch for $($entry.Name)."
            }
            $backupSha256 = $null
            if ($entry.Changed -and $entry.HadPreviousTarget) {
                $backupFullPath = [IO.Path]::GetFullPath([string]$entry.BackupPath)
                if (-not (Test-Sha256Text $entry.PreviousSha256)) {
                    throw "Cannot verify old generation backup for $($entry.Name)."
                }
                if ($backupFullPath.StartsWith($installPrefix, [StringComparison]::OrdinalIgnoreCase)) {
                    $stagedBackupPath = Join-Path $stageRoot $backupFullPath.Substring($installPrefix.Length)
                    New-Item -ItemType Directory -Path (Split-Path -Parent $stagedBackupPath) -Force | Out-Null
                    [IO.File]::Copy($entry.TargetPath, $stagedBackupPath, $false)
                    $backupSha256 = Get-FileSha256 $stagedBackupPath
                    if ($backupSha256 -cne $entry.PreviousSha256) {
                        throw "Old generation changed while staging its backup: $($entry.TargetPath)"
                    }
                }
                else {
                    $externalBackupEntries.Add($index)
                }
            }
            $transactionEntries.Add([pscustomobject]@{
                    Name = [string]$entry.Name
                    StagedPath = $stagedPath
                    TargetPath = [string]$entry.TargetPath
                    BackupPath = [string]$entry.BackupPath
                    BackupSha256 = $backupSha256
                    HadPreviousTarget = [bool]$entry.HadPreviousTarget
                    Changed = [bool]$entry.Changed
                })
        }
        $transaction.NewGeneration = Get-CodexRuntimeGeneration -Root $stageRoot
        Write-CodexPublishTransactionJournal -Transaction $transaction
        if ($null -ne $BuildLease -and $null -ne $BuildLease.Value) {
            $BuildLease.Value.Dispose()
            $BuildLease.Value = $null
        }
        # The staging tree is complete and independently recoverable before
        # an external streaming backup can be interrupted.
        foreach ($index in $externalBackupEntries) {
            $entry = $Entries[$index]
            $backupFullPath = [IO.Path]::GetFullPath([string]$entry.BackupPath)
            $partial = "$backupFullPath.$transactionId.partial"
            # Record exact ownership before CreateNew. Recovery removes
            # only this unpublished name, not an existing final backup.
            $transaction.ExternalBackups += [pscustomobject]@{
                Path = $backupFullPath; ExpectedSha256 = $entry.PreviousSha256
            }
            Write-CodexPublishTransactionJournal -Transaction $transaction
            New-Item -ItemType Directory -Path (Split-Path -Parent $backupFullPath) -Force | Out-Null
            $backupStream = [IO.File]::Open($partial, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
            try {
                $backupSource = [IO.File]::OpenRead($entry.TargetPath)
                try { $backupSource.CopyTo($backupStream); $backupStream.Flush($true) }
                finally { $backupSource.Dispose() }
            }
            finally { $backupStream.Dispose() }
            $backupSha256 = Get-FileSha256 $partial
            if ($backupSha256 -cne $entry.PreviousSha256) {
                throw "Old generation changed while copying its backup: $($entry.TargetPath)"
            }
            [IO.File]::Move($partial, $backupFullPath)
            $transactionEntries[$index].BackupSha256 = $backupSha256
        }
        $transaction.Phase = "Prepared"
        $transaction.Entries = @($transactionEntries)
        Write-CodexPublishTransactionJournal -Transaction $transaction
        return $transaction
    }
    catch {
        # Recover only proven ownership. If preparation was interrupted while
        # staging, an incomplete tree has no exact generation proof; retain it
        # and the journal for reconciliation rather than deleting unknown bytes.
        try { [void](Recover-CodexRuntimeBundleTransaction -JournalPath $JournalPath) }
        catch { Write-Warning "Runtime preparation recovery deferred: $($_.Exception.Message)" }
        throw
    }
}

function Activate-CodexRuntimeBundleTransaction {
    param([object]$Transaction)

    Assert-CodexRuntimeGeneration -Path $Transaction.InstallDir -Expected $Transaction.PreviousGeneration -JournalPath $Transaction.JournalPath
    Assert-CodexRuntimeGeneration -Path $Transaction.StageRoot -Expected $Transaction.NewGeneration -JournalPath $Transaction.JournalPath
    Assert-CodexRuntimeGeneration -Path $Transaction.RollbackRoot -Expected $null -JournalPath $Transaction.JournalPath
    $Transaction.Phase = "Deactivating"
    Write-CodexPublishTransactionJournal -Transaction $Transaction
    if ($Transaction.HadPreviousInstall) {
        [IO.Directory]::Move($Transaction.InstallDir, $Transaction.RollbackRoot)
    }
    $Transaction.Phase = "Activating"
    Write-CodexPublishTransactionJournal -Transaction $Transaction
    [IO.Directory]::Move($Transaction.StageRoot, $Transaction.InstallDir)
    $Transaction.Phase = "ActivePendingVerification"
    Write-CodexPublishTransactionJournal -Transaction $Transaction
}

function Complete-CodexRuntimeBundleTransaction {
    param([object]$Transaction, [ref]$Committed)

    $Transaction.Phase = "Committed"
    Write-CodexPublishTransactionJournal -Transaction $Transaction
    $Committed.Value = $true
    try {
        $routingRecord = if ($null -ne $userActivationMutex) { Read-CodexDesktopRoutingJournal }
        [void](Recover-CodexRuntimeBundleTransaction -JournalPath $Transaction.JournalPath -DesktopRouting $routingRecord -Force:$Force)
    }
    catch {
        # The durable Committed phase is the commit point. Leave the journal
        # behind so the next mutex holder can finish cleanup without rolling
        # back a bundle that was already made active and verified.
        Write-Warning "Runtime bundle committed; deferred transaction cleanup: $($_.Exception.Message)"
    }
    Write-ProofLine "bundleTransaction" "committed: $($Transaction.TransactionId)"
}

function Assert-CodexDesktopRoutingJournalOwner {
    param([object]$Record, [object]$Transaction)

    if ($Record.TransactionId -cne [string]$Transaction.TransactionId -or
        [IO.Path]::GetFullPath($Record.BundleJournalPath) -ine [IO.Path]::GetFullPath($Transaction.JournalPath)) {
        throw "Desktop routing transaction does not match its owning runtime bundle journal: $($Record.JournalPath)"
    }
}

function Recover-CodexRuntimeBundleTransaction {
    param([string]$JournalPath, [switch]$Force, [object]$DesktopRouting)

    if (-not (Test-Path -LiteralPath $JournalPath -PathType Leaf)) {
        return $false
    }
    try {
        $transaction = Get-Content -LiteralPath $JournalPath -Raw -Encoding UTF8 | ConvertFrom-Json
    }
    catch {
        throw "Cannot recover pending runtime bundle transaction; journal is unreadable: $JournalPath. $($_.Exception.Message)"
    }
    if ($transaction.SchemaVersion -eq 1) {
        throw "Legacy runtime journal has no generation identities. Do not move or remove its directories until reconciled manually: $JournalPath"
    }
    if ($transaction.SchemaVersion -ne 2 -or $null -eq $transaction.Entries -or
        [string]::IsNullOrWhiteSpace([string]$transaction.InstallDir) -or
        $transaction.RoutingOnly -isnot [bool] -or [string]$transaction.TransactionId -cnotmatch '^[0-9a-f]{32}$') {
        throw "Cannot recover pending runtime bundle transaction; journal schema is invalid: $JournalPath"
    }
    $transaction.JournalPath = $JournalPath
    if ($null -ne $DesktopRouting) {
        Assert-CodexDesktopRoutingJournalOwner -Record $DesktopRouting -Transaction $transaction
    }
    # The journal is persisted input, not authority over arbitrary siblings.
    # Validate every destructive target before even rewriting the journal,
    # including the committed-cleanup path.
    $journalFullPath = [IO.Path]::GetFullPath($JournalPath)
    $journalName = [IO.Path]::GetFileName($journalFullPath)
    $journalMatch = [regex]::Match($journalName, '^\.(.+)\.codex-local-publish\.transaction\.json$')
    if (-not $journalMatch.Success -or
        [string]$transaction.TransactionId -cnotmatch '\A[A-Za-z0-9_-]+\z') {
        throw "Cannot recover runtime bundle transaction with an invalid journal identity: $JournalPath"
    }
    $installLeaf = $journalMatch.Groups[1].Value
    $installParent = [IO.Path]::GetDirectoryName($journalFullPath)
    $expectedPaths = @{
        InstallDir = [IO.Path]::Combine($installParent, $installLeaf)
        StageRoot = [IO.Path]::Combine($installParent, ".$installLeaf.bundle.$($transaction.TransactionId)")
        RollbackRoot = [IO.Path]::Combine($installParent, ".$installLeaf.rollback.$($transaction.TransactionId)")
    }
    foreach ($name in $expectedPaths.Keys) {
        $candidate = [IO.Path]::GetFullPath([string]$transaction.$name)
        if (-not [string]::Equals($candidate, $expectedPaths[$name], [StringComparison]::OrdinalIgnoreCase)) {
            throw "Cannot recover runtime bundle transaction with an unowned ${name}: $candidate"
        }
        if (Test-Path -LiteralPath $candidate) {
            $item = Get-Item -LiteralPath $candidate -Force
            if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                throw "Cannot recover runtime bundle transaction through a reparse point: $candidate"
            }
        }
    }
    $failedRoot = "$($expectedPaths.StageRoot).failed"
    if (Test-Path -LiteralPath $failedRoot) {
        if (((Get-Item -LiteralPath $failedRoot -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            throw "Cannot recover runtime bundle transaction through a reparse point: $failedRoot"
        }
    }
    $originalPhase = $transaction.Phase
    if ($originalPhase -notin @("Preparing", "Prepared", "Deactivating", "Activating", "ActivePendingVerification", "Recovering", "RolledBack", "Committed") -or
        $transaction.HadPreviousInstall -isnot [bool]) {
        throw "Cannot recover runtime bundle transaction with an invalid phase or previous-install state: $JournalPath"
    }
    $preparationOnly = $originalPhase -eq "Preparing" -or $originalPhase -eq "Prepared"
    if ($transaction.RoutingOnly) {
        if ($originalPhase -notin @("Prepared", "Committed") -or
            (Test-Path -LiteralPath $transaction.StageRoot) -or (Test-Path -LiteralPath $transaction.RollbackRoot) -or
            (Test-Path -LiteralPath $failedRoot) -or @($transaction.ExternalBackups).Count -ne 0) {
            throw "Ambiguous routing-only transaction residue. Journal retained: $JournalPath"
        }
    }
    else {
        if (($transaction.HadPreviousInstall -and -not (Test-Sha256Text $transaction.PreviousGeneration)) -or
            (-not $transaction.HadPreviousInstall -and $null -ne $transaction.PreviousGeneration) -or
            ($originalPhase -ne "Preparing" -and -not (Test-Sha256Text $transaction.NewGeneration))) {
            throw "Runtime transaction generation proof is missing. Journal retained: $JournalPath"
        }
    }

    $recoveryRoots = @()
    $moveActiveAside = $false
    $restoreRollback = $false
    if (-not $transaction.RoutingOnly) {
        $stage = Get-CodexRuntimeGeneration -Root $transaction.StageRoot
        $rollback = Get-CodexRuntimeGeneration -Root $transaction.RollbackRoot
        $failed = Get-CodexRuntimeGeneration -Root $failedRoot
        $old = $transaction.PreviousGeneration
        $new = $transaction.NewGeneration
        if (($null -ne $stage -and $stage -cne $new) -or
            ($null -ne $rollback -and $rollback -cne $old) -or
            ($null -ne $failed -and $failed -cne $new)) {
            throw "Runtime transaction residue does not match its recorded generation. Contents and journal retained: $JournalPath"
        }
        $recoveryRoots = @(
            if ($null -ne $stage) { $transaction.StageRoot }
            if ($null -ne $rollback) { $transaction.RollbackRoot }
            if ($null -ne $failed) { $failedRoot }
        )
        if ($originalPhase -eq "Committed") {
            # Cleanup never moves the already committed InstallDir.
            if ($null -ne $stage -or $null -ne $failed) {
                throw "Unexpected committed transaction residue. Journal retained: $JournalPath"
            }
        }
        elseif ($preparationOnly -or $originalPhase -eq "RolledBack") {
            if ($null -ne $rollback -or ($preparationOnly -and $null -ne $failed)) {
                throw "Unexpected runtime transaction residue. Journal retained: $JournalPath"
            }
            if ($originalPhase -eq "RolledBack") {
                Assert-CodexRuntimeGeneration -Path $transaction.InstallDir -Expected $old -JournalPath $JournalPath
            }
        }
        else {
            $install = Get-CodexRuntimeGeneration -Root $transaction.InstallDir
            # Validate the exact role and placement of every extant generation
            # before any directory is moved, including after an interrupted recovery.
            if ($null -ne $stage -and $null -ne $failed) {
                throw "Ambiguous staged and failed runtime generations. Journal retained: $JournalPath"
            }
            if ($null -ne $rollback) {
                if ($null -ne $install -and ($install -cne $new -or $null -ne $failed -or $null -ne $stage)) {
                    throw "Installed runtime does not match the interrupted activation. Contents and journal retained: $JournalPath"
                }
                $moveActiveAside = $null -ne $install
                $restoreRollback = $true
            }
            elseif ($transaction.HadPreviousInstall) {
                if ($install -cne $old -or ($originalPhase -ne "Recovering" -and
                    ($originalPhase -ne "Deactivating" -or $null -eq $stage -or $null -ne $failed))) {
                    throw "Previous installation rollback is missing or ambiguous. Contents and journal retained: $JournalPath"
                }
            }
            elseif ($null -ne $install) {
                if ($install -cne $new -or $null -ne $stage -or $null -ne $failed -or $originalPhase -eq "Deactivating") {
                    throw "Installed runtime does not match the interrupted first activation. Contents and journal retained: $JournalPath"
                }
                $moveActiveAside = $true
            }
            if ($moveActiveAside) { $recoveryRoots += $transaction.InstallDir }
        }
    }
    if ($recoveryRoots.Count -gt 0) {
        # Recovery can replace/remove bundle directories too. Apply the same
        # cross-home process protection as normal publishing before mutation.
        $script:RunningTargetProcessProbeError = $null
        $script:RunningTargetProcessProbeWarnings = [System.Collections.Generic.List[string]]::new()
        $recoveryPaths = @(
            foreach ($root in $recoveryRoots) {
                # Older journals can still contain sandbox helpers: retain their
                # process-safety checks during recovery, never build or install them anew.
                foreach ($relative in @("codex.exe", "codex-code-mode-host.exe", "codex-rg.exe", "codex-resources\codex-windows-sandbox-setup.exe", "codex-resources\codex-command-runner.exe")) {
                    Join-Path $root $relative
                }
            }
        )
        $recoveryProcesses = @(Get-RunningCodexBundleProcesses -BundlePaths $recoveryPaths)
        if (-not [string]::IsNullOrWhiteSpace($script:RunningTargetProcessProbeError) -or $script:RunningTargetProcessProbeWarnings.Count -gt 0) {
            throw "Cannot safely recover runtime bundle: process detection was indeterminate. Journal retained: $JournalPath"
        }
        Assert-CodexProcessesMayBeStopped -Processes $recoveryProcesses -Force:$Force
    }
    Remove-CodexPartialExternalBackups -Transaction $transaction
    if ($null -ne $DesktopRouting -and $originalPhase -ne "Committed") {
        Restore-CodexDesktopUserRouting -Record $DesktopRouting
    }
    if ($originalPhase -notin @("Committed", "RolledBack") -and -not $preparationOnly) {
        $transaction.Phase = "Recovering"
        Write-CodexPublishTransactionJournal -Transaction $transaction
        if ($moveActiveAside) {
            Assert-CodexRuntimeGeneration -Path $transaction.InstallDir -Expected $new -JournalPath $JournalPath
            [IO.Directory]::Move($transaction.InstallDir, $failedRoot)
        }
        if ($restoreRollback) {
            Assert-CodexRuntimeGeneration -Path $transaction.RollbackRoot -Expected $old -JournalPath $JournalPath
            [IO.Directory]::Move($transaction.RollbackRoot, $transaction.InstallDir)
        }
        $transaction.Phase = "RolledBack"
        Write-CodexPublishTransactionJournal -Transaction $transaction
    }
    if (-not [string]::IsNullOrWhiteSpace([string]$transaction.StageRoot) -and (Test-Path -LiteralPath $transaction.StageRoot -PathType Container)) {
        Assert-CodexRuntimeGeneration -Path $transaction.StageRoot -Expected $transaction.NewGeneration -JournalPath $JournalPath
        Remove-Item -LiteralPath $transaction.StageRoot -Recurse -Force
    }
    if (-not [string]::IsNullOrWhiteSpace([string]$transaction.RollbackRoot) -and (Test-Path -LiteralPath $transaction.RollbackRoot -PathType Container)) {
        Assert-CodexRuntimeGeneration -Path $transaction.RollbackRoot -Expected $transaction.PreviousGeneration -JournalPath $JournalPath
        Remove-Item -LiteralPath $transaction.RollbackRoot -Recurse -Force
    }
    if (Test-Path -LiteralPath $failedRoot -PathType Container) {
        Assert-CodexRuntimeGeneration -Path $failedRoot -Expected $transaction.NewGeneration -JournalPath $JournalPath
        Remove-Item -LiteralPath $failedRoot -Recurse -Force
    }
    # Remove the participant first, so a crash cannot leave a routing
    # record whose bundle commit point is no longer recoverable.
    if ($null -ne $DesktopRouting) {
        Remove-Item -LiteralPath $DesktopRouting.JournalPath -Force
    }
    Remove-Item -LiteralPath $JournalPath -Force
    if ($preparationOnly) {
        Write-ProofLine "bundleTransactionRecovery" "discarded unactivated preparation: $($transaction.TransactionId)"
    }
    elseif ($originalPhase -eq "Committed") {
        Write-ProofLine "bundleTransactionRecovery" "finalized committed transaction: $($transaction.TransactionId)"
    }
    else {
        Write-ProofLine "bundleTransactionRecovery" "rolled back: $($transaction.TransactionId)"
    }
    return $true
}

function Recover-PendingDesktopRoutingTransaction {
    param([switch]$Force)

    $record = Read-CodexDesktopRoutingJournal
    if ($null -eq $record) { return }
    $journalPath = [IO.Path]::GetFullPath($record.BundleJournalPath)
    $name = [regex]::Match([IO.Path]::GetFileName($journalPath), '^\.(.+)\.codex-local-publish\.transaction\.json$')
    if (-not $name.Success) { throw "Invalid runtime owner in Desktop routing journal: $journalPath" }
    $owner = Join-Path (Split-Path -Parent $journalPath) $name.Groups[1].Value
    $runtimeLock = Enter-CodexLocalPublishMutex -InstallDir $owner
    try {
        $routingLock = Enter-CodexUserActivationMutex
        try {
            # The unlocked record provided only a locator. Re-read under both
            # locks, never operate on a participant now owned by another root.
            $current = Read-CodexDesktopRoutingJournal
            if ($null -eq $current) { return }
            if ($current.TransactionId -cne $record.TransactionId -or
                [IO.Path]::GetFullPath($current.BundleJournalPath) -ine $journalPath) {
                throw "Desktop routing participant changed while acquiring recovery ownership; rerun publish."
            }
            if (-not (Recover-CodexRuntimeBundleTransaction -JournalPath $journalPath -DesktopRouting $current -Force:$Force)) {
                throw "Missing runtime bundle journal for Desktop routing recovery: $journalPath"
            }
        }
        finally { Exit-CodexUserActivationMutex -Mutex $routingLock }
    }
    finally { Exit-CodexLocalPublishMutex -Lock $runtimeLock }
}

function Initialize-CodexBackupRoot {
    param([string]$BackupDir)

    $markerName = ".codex-local-publish-backups"
    $markerValue = "KD4 codex local publish backups v1"
    if (Test-Path -LiteralPath $BackupDir -PathType Container) {
        $directory = Get-Item -LiteralPath $BackupDir -Force
        if (($directory.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            throw "Backup directory must not be a reparse point: $BackupDir"
        }
        $markerPath = Join-Path $BackupDir $markerName
        if (Test-Path -LiteralPath $markerPath -PathType Leaf) {
            if ((Get-Content -LiteralPath $markerPath -Raw).Trim() -cne $markerValue) {
                throw "Backup directory marker is invalid: $markerPath"
            }
            return
        }
        if (@(Get-ChildItem -LiteralPath $BackupDir -Force).Count -ne 0) {
            throw "Refusing to manage a nonempty unmarked backup directory: $BackupDir"
        }
    }
    else {
        New-Item -ItemType Directory -Path $BackupDir -Force | Out-Null
    }
    Set-Content -LiteralPath (Join-Path $BackupDir $markerName) -Value $markerValue -Encoding UTF8
}

function Remove-OldCodexBackups {
    param(
        [string]$BackupDir,
        [string]$ArtifactName = "codex",
        [int]$Keep = 10,
        [AllowNull()]
        [string]$ProtectedPath
    )

    if (-not (Test-Path -LiteralPath $BackupDir -PathType Container)) {
        return
    }
    $markerPath = Join-Path $BackupDir ".codex-local-publish-backups"
    if (-not (Test-Path -LiteralPath $markerPath -PathType Leaf) -or
        (Get-Content -LiteralPath $markerPath -Raw).Trim() -cne "KD4 codex local publish backups v1") {
        throw "Refusing to prune an unmarked backup directory: $BackupDir"
    }

    $protectedFullPath = if (
        [string]::IsNullOrWhiteSpace($ProtectedPath) -or
        -not (Test-Path -LiteralPath $ProtectedPath -PathType Leaf)
    ) {
        $null
    }
    else {
        [System.IO.Path]::GetFullPath($ProtectedPath)
    }
    $unprotectedKeep = if ($null -eq $protectedFullPath) {
        $Keep
    }
    else {
        [Math]::Max(0, $Keep - 1)
    }

    $backupNamePattern = "^$([Regex]::Escape($ArtifactName))-[0-9]{8}T[0-9]{9}Z\.exe$"
    $backups = @(Get-ChildItem -LiteralPath $BackupDir -Filter "$ArtifactName-*.exe" -File |
        Where-Object {
            $_.Name -match $backupNamePattern -and
            (
                $null -eq $protectedFullPath -or
                -not [string]::Equals(
                    [System.IO.Path]::GetFullPath($_.FullName),
                    $protectedFullPath,
                    [System.StringComparison]::OrdinalIgnoreCase
                )
            )
        } |
        Sort-Object -Property Name -Descending)
    $old = @($backups | Select-Object -Skip $unprotectedKeep)
    foreach ($backup in $old) {
        Remove-Item -LiteralPath $backup.FullName -Force
    }
    if ($old.Count -gt 0) {
        Write-ProofLine "backupPruned" $old.Count
    }
}

function Enter-CodexLocalPublishMutex {
    param([string]$InstallDir,
        [ValidateSet("Runtime", "Desktop", "Backups")][string]$ResourceKind = "Runtime")

    # Lock order: build lease, runtime, Desktop, backup root, shared User
    # routing. Never retain one runtime lock while taking another.
    $owner = if ($ResourceKind -eq "Desktop") {
        $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
        try { $identity.User.Value }
        finally { $identity.Dispose() }
    } else {
        [IO.Path]::GetFullPath($InstallDir).TrimEnd('\').ToUpperInvariant()
    }
    $key = Get-TextSha256 -Value "$($ResourceKind):$owner"
    $mutex = [System.Threading.Mutex]::new($false, "Global\CodexLocalPublish.$key")
    try {
        $hasMutex = $false
        try {
            $hasMutex = $mutex.WaitOne([TimeSpan]::FromSeconds(30))
        }
        catch [System.Threading.AbandonedMutexException] {
            $hasMutex = $true
        }

        if (-not $hasMutex) {
            throw "Another publication owns $ResourceKind resource: $owner"
        }

        return [pscustomobject]@{
            Mutex = $mutex
            Held = $true
        }
    }
    catch {
        $mutex.Dispose()
        throw
    }
}

function Exit-CodexLocalPublishMutex {
    param(
        [AllowNull()]
        [object]$Lock
    )

    if ($null -eq $Lock) {
        return
    }

    try {
        if ($Lock.Held) {
            $Lock.Mutex.ReleaseMutex()
        }
    }
    finally {
        $Lock.Mutex.Dispose()
    }
}

# PGO orchestration imports the consolidated function surface without publishing.
if ($ImportOnly) {
    return
}

$repoRoot = Get-RepoRoot -Override $RepoRoot
if ($PublishForkFrontend) {
    if ([string]::IsNullOrWhiteSpace($ForkRoot)) {
        $ForkRoot = Join-Path (Split-Path -Parent $repoRoot) "Codex-Fork"
    }
    $ForkRoot = Resolve-AbsolutePath $ForkRoot
    if (-not $BuildOnly -and -not $PrintBuiltCodexPath) {
        foreach ($member in @("patches\deployment.py", "app\ChatGPT.exe", "Launch Codex Fork.cmd")) {
            if (-not (Test-Path -LiteralPath (Join-Path $ForkRoot $member) -PathType Leaf)) {
                throw "Fork frontend is unavailable: $ForkRoot\$member. Select the editable installation with -ForkRoot."
            }
        }
    }
}
$pgoConfiguration = Get-LocalPublishPgoConfiguration -RepoRoot $repoRoot -Profile $Profile `
    -GenerateDirectory $PgoGenerateDirectory -ProfileData $PgoProfileData
if ($null -ne $pgoConfiguration -and $pgoConfiguration.mode -eq "generate" -and -not $BuildOnly -and -not $PrintBuiltCodexPath) {
    throw "Instrumented PGO bundles are training-only; use -BuildOnly, never publish them to Desktop."
}
if ($null -ne $pgoConfiguration -and $SourceBundleManifest) {
    throw "PGO profiles build from this checkout; -SourceBundleManifest is not supported."
}
$publishCommand = Get-LocalPublishCommand -Profile $Profile
if ($PrintBuiltCodexPath) {
    Write-Output (Get-BuiltCodexPath -RepoRoot $repoRoot -Profile $Profile)
    return
}

if ([string]::IsNullOrWhiteSpace($InstallDir)) {
    $InstallDir = Get-DefaultInstallDir
}
else {
    $InstallDir = Resolve-AbsolutePath $InstallDir
}

if ([string]::IsNullOrWhiteSpace($LocalCodexHome)) {
    $LocalCodexHome = Get-DefaultLocalCodexHome
}
else {
    $LocalCodexHome = Resolve-AbsolutePath $LocalCodexHome
}

if ([string]::IsNullOrWhiteSpace($LocalCodexSqliteHome)) {
    $LocalCodexSqliteHome = Get-DefaultLocalCodexSqliteHome -LocalCodexHome $LocalCodexHome
}
else {
    $LocalCodexSqliteHome = Resolve-AbsolutePath $LocalCodexSqliteHome
}

$hasExplicitSourceBinary = @(
    $SourceExe,
    $SourceCodeModeHostExe
) | Where-Object { -not [string]::IsNullOrWhiteSpace($_) } | Select-Object -First 1
$sourceBundle = $null
# Builds stamp and publish only Cargo's outputs; any other binary must arrive
# as a digest-verified bundle.
if ($null -ne $hasExplicitSourceBinary -and [string]::IsNullOrWhiteSpace($SourceBundleManifest)) {
    throw "Explicit source binaries require -SkipBuild -SourceBundleManifest so target, version, bundle identity, and digests are verified."
}
if (-not [string]::IsNullOrWhiteSpace($SourceBundleManifest)) {
    if (-not $SkipBuild) {
        throw "-SourceBundleManifest requires -SkipBuild."
    }
    $sourceBundle = Resolve-SourceBundleManifest -ManifestPath $SourceBundleManifest
    $SourceExe = Resolve-AbsolutePath $sourceBundle.Codex
    $SourceCodeModeHostExe = Resolve-AbsolutePath $sourceBundle.CodeModeHost
    Write-ProofLine "sourceBundleId" $sourceBundle.BundleId
    Write-ProofLine "sourceBundleVersion" $sourceBundle.Version
    Write-ProofLine "sourceBundleTarget" $sourceBundle.Target
    if ($null -ne $sourceBundle.BuildReceipt) {
        Write-ProofLine "sourceBuildReceiptSha256" $sourceBundle.BuildReceipt.Sha256
    }
}

if ($null -eq $sourceBundle) {
    $SourceExe = Get-BuiltCodexPath -RepoRoot $repoRoot -Profile $Profile
    $SourceCodeModeHostExe = Get-BuiltCodeModeHostPath -RepoRoot $repoRoot -Profile $Profile
    $sourceRipgrepExe = Get-BuiltRipgrepPath -RepoRoot $repoRoot -Profile $Profile
}

if ([string]::IsNullOrWhiteSpace($BackupDir)) {
    $BackupDir = Join-Path $LocalCodexHome "publisher-state\backups"
}
else {
    $BackupDir = Resolve-AbsolutePath $BackupDir
}

$targetPath = Join-Path $InstallDir "codex.exe"
$codeModeHostTargetPath = Join-Path $InstallDir "codex-code-mode-host.exe"
$ripgrepTargetPath = Join-Path $InstallDir "codex-rg.exe"
# Legacy installed helpers are unmanaged carry-forward files, not build inputs.
# Still protect running old-version children before swapping the install directory.
$bundleTargetPaths = @($targetPath, $codeModeHostTargetPath,
    $ripgrepTargetPath,
    (Join-Path $InstallDir "codex-resources\codex-windows-sandbox-setup.exe"),
    (Join-Path $InstallDir "codex-resources\codex-command-runner.exe"))
$backupStamp = (Get-Date).ToUniversalTime().ToString("yyyyMMddTHHmmssfffZ")
$backupPath = Join-Path $BackupDir "codex-$backupStamp.exe"
$codeModeHostBackupPath = Join-Path $BackupDir "codex-code-mode-host-$backupStamp.exe"
$ripgrepBackupPath = Join-Path $BackupDir "codex-rg-$backupStamp.exe"
$buildStampPath = if ($null -eq $sourceBundle) { Get-BuildStampPath -RepoRoot $repoRoot -Profile $Profile }
$installParentForTransaction = Split-Path -Parent ([IO.Path]::GetFullPath($InstallDir))
$installLeafForTransaction = Split-Path -Leaf ([IO.Path]::GetFullPath($InstallDir))
$publishTransactionJournalPath = Join-Path $installParentForTransaction ".$installLeafForTransaction.codex-local-publish.transaction.json"

Write-ProofLine "action" $(if ($DryRun) { "DRY-RUN" } elseif ($BuildOnly) { "build-only" } else { "publish" })
Write-ProofLine "profile" $Profile
Write-ProofLine "sourceBuildStalePolicy" $(if ($FailOnStaleSourceBuild) { "fail" } else { "report" })


if ($BuildOnly -and $SkipBuild) {
    throw "-BuildOnly cannot be combined with -SkipBuild."
}

# Don't make recovery of a previous User routing change depend on a
# successful build, or on the new invocation choosing the same InstallDir.
if (-not $BuildOnly -and -not $DryRun) {
    Recover-PendingDesktopRoutingTransaction -Force:$Force
}

$buildLease = $null
try {
if (-not $DryRun -and $null -eq $sourceBundle) {
    # Keep ownership metadata outside source status/fingerprints, including
    # minimal checkouts whose target directory is not yet ignored.
    $leaseHasher = [Security.Cryptography.SHA256]::Create()
    try {
        $leaseKey = [BitConverter]::ToString($leaseHasher.ComputeHash([Text.Encoding]::UTF8.GetBytes([IO.Path]::GetFullPath($buildStampPath).ToLowerInvariant()))).Replace("-", "").ToLowerInvariant()
    }
    finally { $leaseHasher.Dispose() }
    $buildLeasePath = Join-Path ([IO.Path]::GetTempPath()) "codex-publish-build-$leaseKey.lock"
    [void][IO.Directory]::CreateDirectory((Split-Path -Parent $buildLeasePath))
    try {
        $buildLease = [IO.File]::Open($buildLeasePath, [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None)
    }
    catch {
        throw "Publish build target is already owned or unavailable: $buildLeasePath. $($_.Exception.Message)"
    }
}

$sourceBuildStampMustRemainValid = $false
$localBuildReceipt = $null
$localBuildReceiptPath = if ($null -eq $sourceBundle) { Join-Path (Split-Path -Parent $SourceExe) "build-receipt.json" }
if ($SkipBuild -and $null -eq $sourceBundle) {
    $rawSkipDecision = Get-AutoSkipBuildDecision `
        -RepoRoot $repoRoot -StampPath $buildStampPath -Profile $Profile `
        -SourceExe $SourceExe -SourceCodeModeHostExe $SourceCodeModeHostExe
    Write-ProofLine 'sourceBuildStampValidation' $rawSkipDecision.Reason
    if (-not $rawSkipDecision.CanSkip) {
        throw "SkipBuild requires a matching record of the local input inventory and exact artifact bytes, or -SourceBundleManifest; timestamps cannot prove build origin. Run $publishCommand. $($rawSkipDecision.Reason)"
    }
    $sourceBuildStampMustRemainValid = $true
}
if (-not $SkipBuild -and -not $BuildOnly) {
    # This tracked inventory is drift evidence, not a frozen Cargo dependency
    # closure. Only an explicit -SkipBuild may select previously built artifacts.
    Write-ProofLine "autoSkipBuild" "false"
    Write-ProofLine "autoSkipBuildReason" "local input inventory is not a complete Cargo dependency closure"
}

if (-not $SkipBuild) {
    $buildInputFingerprintBefore = $null
    if (-not $DryRun) {
        $buildInputFingerprintBefore = Get-LocalPublishBuildInputFingerprint -RepoRoot $repoRoot
        if (-not (Test-Sha256Text -Value $buildInputFingerprintBefore)) {
            throw "Could not fingerprint local publish inputs before the build; refusing to produce an unbound build."
        }
        Remove-BuildStamp -StampPath $buildStampPath
        if ([IO.File]::Exists($localBuildReceiptPath)) { [IO.File]::Delete($localBuildReceiptPath) }
    }
    $buildObservation = $null
    Invoke-CodexBuild -RepoRoot $repoRoot -Profile $Profile -BuildObservation ([ref]$buildObservation) -DryRun:$DryRun
    if (-not $DryRun -and $null -ne $buildInputFingerprintBefore) {
        $buildInputSnapshotAfter = Get-LocalPublishBuildInputSnapshot -RepoRoot $repoRoot
        $buildInputFingerprintAfter = if ($null -eq $buildInputSnapshotAfter) {
            $null
        }
        else {
            $buildInputSnapshotAfter.Fingerprint
        }
        if (-not (Test-Sha256Text -Value $buildInputFingerprintAfter)) {
            throw "Could not fingerprint local publish inputs after build; refusing to publish an unbound build."
        }
        if ($buildInputFingerprintBefore -cne $buildInputFingerprintAfter) {
            throw "Local publish inputs changed during the build; rerun publish so the artifacts match one source snapshot."
        }
        $localBuildReceipt = Write-LocalPublishBuildReceipt -RepoRoot $repoRoot -Snapshot $buildInputSnapshotAfter `
            -Build $buildObservation -SourceExe $SourceExe -SourceCodeModeHostExe $SourceCodeModeHostExe
        Write-BuildStamp `
            -StampPath $buildStampPath `
            -Profile $Profile `
            -SourceFingerprint $buildInputFingerprintAfter `
            -BuildReceipt $localBuildReceipt `
            -SourceNewestUtc $buildInputSnapshotAfter.NewestWriteUtc
        $sourceBuildStampMustRemainValid = $true
        Write-ProofLine "buildStamp" "written: content and artifact hashes recorded"
    }
}
else {
    Write-ProofLine "buildCommand" "<skipped>"
}

if ($BuildOnly) {
    Write-ProofLine "buildOnly" "true"
    Write-ProofLine "builtCodexPath" (Get-BuiltCodexPath -RepoRoot $repoRoot -Profile $Profile)
    Write-ProofLine "builtCodeModeHostPath" (Get-BuiltCodeModeHostPath -RepoRoot $repoRoot -Profile $Profile)
    Write-ProofLine "builtRipgrepPath" $sourceRipgrepExe
    Write-ProofLine "buildStampPath" $buildStampPath
    if ($null -ne $localBuildReceipt) {
        Write-ProofLine "buildReceiptPath" $localBuildReceipt.Path
        Write-ProofLine "sourceBuildReceiptSha256" $localBuildReceipt.Sha256
    }
    exit 0
}


Write-ProofLine "sourcePath" $SourceExe
if (-not (Test-Path -LiteralPath $SourceExe -PathType Leaf)) {
    if (-not $DryRun) {
        throw "Source Codex binary does not exist: $SourceExe"
    }
    Write-ProofLine "sourceMissing" "true"
}
else {
    Write-ProofLine "sourceMissing" "false"
}
Write-ProofLine "sourceCodeModeHostPath" $SourceCodeModeHostExe
if (-not (Test-Path -LiteralPath $SourceCodeModeHostExe -PathType Leaf)) {
    if (-not $DryRun) {
        throw "Source code-mode host does not exist: $SourceCodeModeHostExe"
    }
    Write-ProofLine "sourceCodeModeHostMissing" "true"
}
else {
    Write-ProofLine "sourceCodeModeHostMissing" "false"
}
$sourceVersionLines = @(if ($DryRun -and $null -eq $sourceBundle) {
    Get-VersionProofLines -Path $SourceExe
} else {
    Get-VersionProofLines -Path $SourceExe -TimeoutMilliseconds 10000 -Attempts 2
})
Write-VersionProofLinesBlock -Prefix "source" -VersionLines $sourceVersionLines
if ($null -ne $sourceBundle) {
    Assert-SourceBundleVersion -VersionLines $sourceVersionLines -ExpectedVersion $sourceBundle.Version
}
elseif (-not $DryRun -and -not (Test-VersionProofAvailable -VersionLines $sourceVersionLines)) {
    throw "Source Codex binary failed --version verification before activation: $($sourceVersionLines[0])"
}
Write-ProofLine "targetPath" $targetPath
Write-ProofLine "codeModeHostTargetPath" $codeModeHostTargetPath
Write-ProofLine "targetKind" "local CLI/TUI payload used by Codex Desktop; launching it directly opens a terminal."
$publishLock = $null
$desktopPublishLock = $null
$backupPublishLock = $null
$userActivationMutex = $null
$publishTransaction = $null
$desktopRoutingSnapshot = $null
$publishCommitted = $false
$restartFailure = $null
try {
if (-not $DryRun) {
    Recover-PendingDesktopRoutingTransaction -Force:$Force
    $publishLock = Enter-CodexLocalPublishMutex -InstallDir $InstallDir
    Write-ProofLine "publishLock" "acquired"
    # If a peer activated this root between startup recovery and this lock,
    # couple matching routing recovery to the shared User PATH mutex.
    if (Test-Path -LiteralPath $publishTransactionJournalPath -PathType Leaf) {
        $recoveryRoutingLock = Enter-CodexUserActivationMutex
        try {
            $pending = Read-CodexDesktopRoutingJournal
            $matching = if ($null -ne $pending -and [IO.Path]::GetFullPath($pending.BundleJournalPath) -ieq $publishTransactionJournalPath) { $pending }
            [void](Recover-CodexRuntimeBundleTransaction -JournalPath $publishTransactionJournalPath -DesktopRouting $matching -Force:$Force)
        }
        finally { Exit-CodexUserActivationMutex -Mutex $recoveryRoutingLock }
    }
}
elseif ((Test-Path -LiteralPath $publishTransactionJournalPath -PathType Leaf) -or
    (Test-Path -LiteralPath (Get-DesktopRoutingJournalPath))) {
    throw "A pending runtime bundle or Desktop routing transaction requires recovery before dry-run proof."
}

$targetBeforeSha256 = Get-FileSha256 $targetPath
$codeModeHostTargetBeforeSha256 = Get-FileSha256 $codeModeHostTargetPath
Write-ProofLine "targetBeforeSha256" $targetBeforeSha256
Write-ProofLine "codeModeHostTargetBeforeSha256" $codeModeHostTargetBeforeSha256
$sourceSha256Mode = "hashed"
$sourceSha256 = Get-CachedLocalPublishFileSha256 -Path $SourceExe -ForceRefresh
$sourceCodeModeHostSha256 = Get-CachedLocalPublishFileSha256 -Path $SourceCodeModeHostExe -ForceRefresh
if ($null -ne $sourceBundle) {
    $observedRoleDigests = @{
        "entrypoint" = $sourceSha256
        "code-mode-host" = $sourceCodeModeHostSha256
    }
    foreach ($role in $observedRoleDigests.Keys) {
        if ($observedRoleDigests[$role] -cne $sourceBundle.RoleDigests[$role]) {
            throw "Source bundle file digest changed after manifest verification: $role"
        }
    }
}
else {
    $sourceRipgrepSha256 = Get-CachedLocalPublishFileSha256 -Path $sourceRipgrepExe -ForceRefresh
    if (-not $DryRun -and -not (Test-Sha256Text $sourceRipgrepSha256)) {
        throw "Search helper is missing or unreadable: $sourceRipgrepExe"
    }
    $ripgrepTargetBeforeSha256 = Get-FileSha256 $ripgrepTargetPath
    Write-ProofLine "sourceRipgrepPath" $sourceRipgrepExe
    Write-ProofLine "sourceRipgrepSha256" $sourceRipgrepSha256
    Write-ProofLine "ripgrepTargetPath" $ripgrepTargetPath
    Write-ProofLine "ripgrepTargetBeforeSha256" $ripgrepTargetBeforeSha256
}
Write-ProofLine "sourceSha256Mode" $sourceSha256Mode
Write-ProofLine "sourceSha256" $sourceSha256
Write-ProofLine "sourceCodeModeHostSha256" $sourceCodeModeHostSha256
# Manifest bundles have their own version/target/digest proof; local Cargo
# inputs and build stamps cannot qualify (or invalidate) those external bytes.
$finalBuildInputSnapshot = if ($null -eq $sourceBundle -and ($SkipBuild -or $sourceBuildStampMustRemainValid)) {
    Get-LocalPublishBuildInputSnapshot -RepoRoot $repoRoot
}
else {
    $null
}
$sourceTreeNewestUtc = if ($null -ne $sourceBundle) {
    $null
}
elseif ($SkipBuild) {
    Get-SourceNewestWriteUtcForProof `
        -SourceSnapshot $finalBuildInputSnapshot `
        -StampPath $buildStampPath
}
else {
    Get-BuildStampNewestWriteUtc -StampPath $buildStampPath
}
$sourceLastWriteUtc = Get-FileLastWriteUtc $SourceExe
$sourceCodeModeHostLastWriteUtc = Get-FileLastWriteUtc $SourceCodeModeHostExe
$targetBeforeLastWriteUtc = Get-FileLastWriteUtc $targetPath
$codeModeHostTargetBeforeLastWriteUtc = Get-FileLastWriteUtc $codeModeHostTargetPath
Write-ProofLine "sourceTreeNewestWriteUtc" (Format-UtcTimestamp $sourceTreeNewestUtc)
Write-ProofLine "sourceLastWriteUtc" (Format-UtcTimestamp $sourceLastWriteUtc)
Write-ProofLine "sourceCodeModeHostLastWriteUtc" (Format-UtcTimestamp $sourceCodeModeHostLastWriteUtc)
Write-ProofLine "targetBeforeLastWriteUtc" (Format-UtcTimestamp $targetBeforeLastWriteUtc)
Write-ProofLine "codeModeHostTargetBeforeLastWriteUtc" (Format-UtcTimestamp $codeModeHostTargetBeforeLastWriteUtc)
$sourceBuildFreshnessProvenByStamp = $false
$sourceBuildStampInvalidated = $false
$sourceBuildStaleByStamp = $false
if ($null -eq $sourceBundle -and ($SkipBuild -or $sourceBuildStampMustRemainValid)) {
    $finalBuildStampDecision = Get-AutoSkipBuildDecision `
        -RepoRoot $repoRoot `
        -StampPath $buildStampPath `
        -Profile $Profile `
        -SourceExe $SourceExe `
        -SourceCodeModeHostExe $SourceCodeModeHostExe `
        -SourceSnapshot $finalBuildInputSnapshot
    Write-ProofLine "sourceBuildStampValidation" $finalBuildStampDecision.Reason
    if ($finalBuildStampDecision.CanSkip -and $finalBuildStampDecision.RipgrepSha256 -ceq $sourceRipgrepSha256) {
        $sourceBuildFreshnessProvenByStamp = $true
    }
    elseif ($sourceBuildStampMustRemainValid) {
        $sourceBuildStampInvalidated = $true
    }
    elseif ($finalBuildStampDecision.StampedArtifactsCurrent) {
        # These exact artifacts are stamped as the build of other inputs, so
        # newer artifact timestamps cannot make them current.
        $sourceBuildStaleByStamp = $true
    }
}
if ($sourceBuildFreshnessProvenByStamp) {
    $codexSourceBuildStale = $false
    $codeModeHostSourceBuildStale = $false
    Write-ProofLine "sourceBuildFreshnessBasis" "content-bound build stamp"
}
elseif ($null -ne $sourceBundle) {
    $codexSourceBuildStale = $false
    $codeModeHostSourceBuildStale = $false
    Write-ProofLine "sourceBuildFreshnessBasis" "digest-bound source bundle manifest"
}
elseif ($sourceBuildStampInvalidated -or $sourceBuildStaleByStamp) {
    $codexSourceBuildStale = $true
    $codeModeHostSourceBuildStale = $true
    Write-ProofLine "sourceBuildFreshnessBasis" $(if ($sourceBuildStampInvalidated) { "content-bound build stamp invalidated before publish" } else { "content-bound build stamp from different publish inputs" })
}
else {
    $codexSourceBuildStale = Test-FileStaleAgainstSource `
        -SourceNewestUtc $sourceTreeNewestUtc `
        -FileLastWriteUtc $sourceLastWriteUtc
    $codeModeHostSourceBuildStale = Test-FileStaleAgainstSource `
        -SourceNewestUtc $sourceTreeNewestUtc `
        -FileLastWriteUtc $sourceCodeModeHostLastWriteUtc
            Write-ProofLine "sourceBuildFreshnessBasis" "source/artifact timestamps"
}
$sourceBuildStale = $codexSourceBuildStale -or $codeModeHostSourceBuildStale
Write-ProofLine "codexSourceBuildStale" $codexSourceBuildStale
Write-ProofLine "codeModeHostSourceBuildStale" $codeModeHostSourceBuildStale
Write-ProofLine "sourceBuildStale" $sourceBuildStale
if ($sourceBuildStale) {
    Write-ProofLine "sourceBuildStaleRemedy" "Run $publishCommand, then restart Codex Desktop."
}
$codexTargetBeforeStale = Test-FileStaleAgainstSource `
    -SourceNewestUtc $sourceLastWriteUtc `
    -FileLastWriteUtc $targetBeforeLastWriteUtc
$codeModeHostTargetBeforeStale = Test-FileStaleAgainstSource `
    -SourceNewestUtc $sourceCodeModeHostLastWriteUtc `
    -FileLastWriteUtc $codeModeHostTargetBeforeLastWriteUtc
$targetBeforeStale = $codexTargetBeforeStale -or $codeModeHostTargetBeforeStale
Write-ProofLine "codexTargetBeforeStale" $codexTargetBeforeStale
Write-ProofLine "codeModeHostTargetBeforeStale" $codeModeHostTargetBeforeStale
Write-ProofLine "targetBeforeStale" $targetBeforeStale
if ($targetBeforeStale) {
    Write-ProofLine "targetBeforeStaleRemedy" "Run $publishCommand, then restart Codex Desktop."
}
$script:RunningTargetProcessProbeError = $null
$script:RunningTargetProcessProbeWarnings = [System.Collections.Generic.List[string]]::new()
$runningTargetProcesses = @(Get-RunningCodexBundleProcesses -BundlePaths $bundleTargetPaths)
if (-not [string]::IsNullOrWhiteSpace($script:RunningTargetProcessProbeError)) {
    Write-ProofLine "runningTargetProcesses" "<unavailable: $script:RunningTargetProcessProbeError>"
}
elseif ($runningTargetProcesses.Count -gt 0) {
    Write-ProofLine "runningTargetProcesses" (Format-ProcessProof $runningTargetProcesses)
}
else {
    Write-ProofLine "runningTargetProcesses" "<none>"
}
if ($script:RunningTargetProcessProbeWarnings.Count -gt 0) {
    Write-ProofLine "runningTargetProcessProbeWarnings" ($script:RunningTargetProcessProbeWarnings -join "; ")
}

$targetExists = Test-Path -LiteralPath $targetPath -PathType Leaf
$codeModeHostTargetExists = Test-Path -LiteralPath $codeModeHostTargetPath -PathType Leaf
$codexBinaryChanged = -not (
    $targetExists -and
    $sourceSha256 -ne "<missing>" -and
    [string]::Equals($sourceSha256, $targetBeforeSha256, [System.StringComparison]::OrdinalIgnoreCase)
)
$codeModeHostBinaryChanged = -not (
    $codeModeHostTargetExists -and
    $sourceCodeModeHostSha256 -ne "<missing>" -and
    [string]::Equals(
        $sourceCodeModeHostSha256,
        $codeModeHostTargetBeforeSha256,
        [System.StringComparison]::OrdinalIgnoreCase
    )
)
$ripgrepBinaryChanged = $false
if ($null -eq $sourceBundle) {
    $ripgrepTargetExists = Test-Path -LiteralPath $ripgrepTargetPath -PathType Leaf
    $ripgrepBinaryChanged = -not $ripgrepTargetExists -or $sourceRipgrepSha256 -cne $ripgrepTargetBeforeSha256
    Write-ProofLine "ripgrepBinaryChanged" $ripgrepBinaryChanged
    if ($ripgrepTargetExists) { Write-ProofLine "ripgrepBackupPath" $ripgrepBackupPath }
}
$binaryChanged = $codexBinaryChanged -or $codeModeHostBinaryChanged -or $ripgrepBinaryChanged
if (-not $binaryChanged -and $null -ne $buildLease) {
    # The equal installed bytes and source stamp have been checked. This
    # no-op path will not consume the build output again.
    $buildLease.Dispose()
    $buildLease = $null
}
Write-ProofLine "codexBinaryChanged" $(if ($codexBinaryChanged) { "true" } else { "false" })
Write-ProofLine "codeModeHostBinaryChanged" $(if ($codeModeHostBinaryChanged) { "true" } else { "false" })
Write-ProofLine "binaryChanged" $(if ($binaryChanged) { "true" } else { "false" })
if (
    $binaryChanged -and
    -not $DryRun -and
    -not $AllowRunningTarget -and
    (
        -not [string]::IsNullOrWhiteSpace($script:RunningTargetProcessProbeError) -or
        $script:RunningTargetProcessProbeWarnings.Count -gt 0
    )
) {
    $probeFailure = if (-not [string]::IsNullOrWhiteSpace($script:RunningTargetProcessProbeError)) {
        $script:RunningTargetProcessProbeError
    }
    else {
        $script:RunningTargetProcessProbeWarnings -join "; "
    }
    throw "Cannot safely publish because running-target process detection was indeterminate: $probeFailure. Rerun after fixing process access, or explicitly use -AllowRunningTarget."
}
Write-DesktopProof
if ($sourceBuildStale) {
    Write-ProofLine "publishReadiness" "blocked: source build stale"
}
elseif ($targetBeforeStale) {
    Write-ProofLine "publishReadiness" "needs publish: target older than source build"
}
elseif ($binaryChanged) {
    Write-ProofLine "publishReadiness" "needs publish: target differs from source build"
}
else {
    Write-ProofLine "publishReadiness" "ready: target already current"
}
if ($binaryChanged) {
    Write-VersionProofBlock -Prefix "targetBefore" -Path $targetPath
}
$skipBuildBlockedByStaleSource = ($SkipBuild -or $sourceBuildStampInvalidated) -and $sourceBuildStale
if ($targetExists) {
    Write-ProofLine "backupPath" $backupPath
}
else {
    Write-ProofLine "backupPath" "<none: target missing>"
}
if ($codeModeHostTargetExists) {
    Write-ProofLine "codeModeHostBackupPath" $codeModeHostBackupPath
}
else {
    Write-ProofLine "codeModeHostBackupPath" "<none: target missing>"
}

$turnHostProcess = $null
if ($binaryChanged) {
    $turnHostProcess = Get-CodexTurnHostProcess -BundlePaths $bundleTargetPaths
}
if ($null -ne $turnHostProcess) {
    $turnHostProof = "Codex thread $env:CODEX_THREAD_ID runs under pid=$($turnHostProcess.Id) ($($turnHostProcess.Path))"
    if ($binaryChanged -and -not $DryRun -and -not $skipBuildBlockedByStaleSource) {
        # The build and its content-bound stamp are complete; stopping the host
        # here would end the turn before it can report.
        Write-ProofLine "activation" "deferred: $turnHostProof; replacing the bundle would end that turn"
        Write-ProofLine "activationCommand" "$publishCommand (run outside this Codex session; Cargo checks build freshness before activation)"
        Write-ProofLine "publishCommitted" "false"
        Write-Output "Build ready; activation deferred. Run $publishCommand outside this Codex session to replace the bundle and restart Desktop."
        exit 0
    }
    if ($binaryChanged -and $DryRun) {
        Write-ProofLine "activation" "would defer: $turnHostProof; the real run builds and stamps, then leaves activation to a run outside this session"
    }
}

if (-not $DryRun -and $binaryChanged -and -not $AllowRunningTarget) {
    # Do not change routing before discovering that stopping a process would
    # require explicit cross-home interruption permission.
    Assert-CodexProcessesMayBeStopped -Processes $runningTargetProcesses -Force:$Force
}

if (-not $DryRun -and ($PublishForkFrontend -or $ConfigureDesktopLocalCli -or $RestartDesktop -or $RestartDesktopIfNeeded)) {
    # Distinct runtime roots are independent only until they share the same
    # user's frontend, routing, or Desktop restart/proof.
    $desktopPublishLock = Enter-CodexLocalPublishMutex -ResourceKind Desktop
}
$frontendChanged = $false
if ($PublishForkFrontend) {
    if ($skipBuildBlockedByStaleSource -and -not $DryRun) {
        Write-Host "frontendPublish: skipped: backend source build stale"
    }
    else {
        $frontendChanged = Invoke-ForkFrontendPublish
    }
}

$desktopRoutingResult = [pscustomobject]@{
    Changed = $false
    RestartRequired = $false
}
$syncDesktopRouting = {
    if ($ConfigureDesktopLocalCli) {
        if ($skipBuildBlockedByStaleSource -and -not $DryRun) {
            Write-ProofLine "desktopLocalCliRouting" "skipped: source build stale"
        }
        else {
            if (-not $DryRun) {
                $desktopRoutingSnapshot = Get-DesktopEnvironmentRoutingSnapshot -EnvironmentTarget Process
                if ($DesktopCliEnvironmentTarget -eq "User") {
                    # Keep read/modify/write and the durable commit or rollback
                    # together. Builds and Process-only routing bypass this lock.
                    $userActivationMutex = Enter-CodexUserActivationMutex
                    if ($null -ne (Read-CodexDesktopRoutingJournal)) {
                        throw "Another Desktop routing transaction is pending; rerun to recover its owning runtime first."
                    }
                }
            }
            Sync-DesktopLocalCliRouting `
                -TargetPath $targetPath `
                -InstallDir $InstallDir `
                -LocalCodexHome $LocalCodexHome `
                -LocalCodexSqliteHome $LocalCodexSqliteHome `
                -DryRun:$DryRun `
                -EnvironmentTarget $DesktopCliEnvironmentTarget `
                -Result ([ref]$desktopRoutingResult) `
                -Transaction ([ref]$publishTransaction) `
                -BundleJournalPath $publishTransactionJournalPath
        }
    }
}

$decideDesktopRestart = {
    $desktopRuntimeProofUnavailable = $false
    if ($RestartDesktopIfNeeded -and -not $RestartDesktop) {
        $RestartDesktop = $binaryChanged -or $frontendChanged -or $desktopRoutingResult.RestartRequired
        if (-not $RestartDesktop -and -not $DryRun) {
            $desktopRuntimeProofFailure = $null
            $runtimeMatches = Test-DesktopRuntimeProof `
                -TargetPath $targetPath `
                -LocalCodexHome $LocalCodexHome `
                -FailureReason ([ref]$desktopRuntimeProofFailure) `
                -ProofUnavailable ([ref]$desktopRuntimeProofUnavailable)
            # Unknown GUI ownership is not evidence that a restart is needed. Do not
            # interrupt an otherwise unchanged Desktop merely to repeat that unknown.
            $RestartDesktop = -not $runtimeMatches -and -not $desktopRuntimeProofUnavailable
            if ($desktopRuntimeProofUnavailable) {
                Write-ProofLine "desktopRuntimeProof" "unverified: $desktopRuntimeProofFailure"
            }
        }
        if (-not $RestartDesktop) {
            if ($desktopRuntimeProofUnavailable) {
                Write-ProofLine "desktopRestart" "not requested: GUI activation is unverified"
            }
            else {
                Write-ProofLine "desktopRestart" "skipped: current runtime or dry-run no-op"
            }
        }
    }
    if ($RestartDesktop) {
        # Probe at the actual restart gate; never reuse ancestry across a gate.
        $restartTurnHostProcess = Get-CodexTurnHostProcess -BundlePaths $bundleTargetPaths
        if ($null -ne $restartTurnHostProcess) {
            $RestartDesktop = $false
            $turnHostProof = "Codex thread $env:CODEX_THREAD_ID runs under pid=$($restartTurnHostProcess.Id) ($($restartTurnHostProcess.Path))"
            Write-ProofLine "desktopRestart" "deferred: $turnHostProof; restart Codex Desktop after this turn"
        }
    }
}

if ($DryRun) {
    . $syncDesktopRouting
    . $decideDesktopRestart
    $staleSourceBuildFailureMessage = $null
    if ($skipBuildBlockedByStaleSource) {
        Write-ProofLine "replace" "not run: source build stale"
        Write-ProofLine "restartRequired" "unknown until rebuild"
        if ($FailOnStaleSourceBuild) {
            $staleSourceBuildFailureMessage = "Dry-run source build is stale. Run $publishCommand, then restart Codex Desktop."
        }
    }
    else {
        Write-ProofLine "replace" $(if ($binaryChanged) { "not run" } else { "not run: target already current" })
        Write-ProofLine "restartRequired" $(if ($binaryChanged -or $frontendChanged -or $desktopRoutingResult.RestartRequired) { "true" } else { "false" })
    }

    if ($RestartDesktop) {
        Restart-CodexDesktop -DryRun -Force:$Force -LocalCliPath $targetPath -LocalCodexHome $LocalCodexHome -LocalCodexSqliteHome $LocalCodexSqliteHome
    }
    if (-not [string]::IsNullOrWhiteSpace($staleSourceBuildFailureMessage)) {
        throw $staleSourceBuildFailureMessage
    }
    exit 0
}

if ($skipBuildBlockedByStaleSource) {
    if ($ConfigureDesktopLocalCli) {
        Write-ProofLine "desktopLocalCliRouting" "skipped: source build stale"
    }
    Write-ProofLine "replace" "blocked: source build stale"
    Write-ProofLine "restartRequired" "unknown until rebuild"
    if ($sourceBuildStampInvalidated) {
        throw "The content-bound build stamp no longer matches the source bundle at the final publish gate. Rerun $publishCommand."
    }
    if ($sourceBuildStaleByStamp) {
        throw "SkipBuild cannot publish these source artifacts because their content-bound build stamp records different publish inputs. Run $publishCommand."
    }
    throw "SkipBuild cannot publish the newest Codex bundle because tracked source files are newer than one or more source artifacts. Run $publishCommand."
}

if ($runningTargetProcesses.Count -gt 0 -and $binaryChanged -and -not $AllowRunningTarget) {
    Stop-RunningCodexTargetProcesses `
        -Processes $runningTargetProcesses `
        -TimeoutSeconds $CloseRunningTargetTimeoutSeconds -Force:$Force
    $script:RunningTargetProcessProbeError = $null
    $script:RunningTargetProcessProbeWarnings = [System.Collections.Generic.List[string]]::new()
    $runningTargetProcesses = @(Get-RunningCodexBundleProcesses -BundlePaths $bundleTargetPaths)
    if (-not [string]::IsNullOrWhiteSpace($script:RunningTargetProcessProbeError)) {
        throw "Cannot safely publish because the post-close running-target process probe failed: $script:RunningTargetProcessProbeError. Rerun after fixing process access, or explicitly use -AllowRunningTarget."
    }
    if ($script:RunningTargetProcessProbeWarnings.Count -gt 0) {
        throw "Cannot safely publish because the post-close running-target process probe was indeterminate: $($script:RunningTargetProcessProbeWarnings -join '; '). Rerun after fixing process access, or explicitly use -AllowRunningTarget."
    }
    if ($runningTargetProcesses.Count -gt 0) {
        throw "Target Codex publish bundle is still running ($((Format-ProcessProof $runningTargetProcesses))). Close Codex Desktop or rerun with -AllowRunningTarget."
    }
    Write-ProofLine "runningTargetProcessesAfterClose" "<none>"
}
elseif ($runningTargetProcesses.Count -gt 0 -and -not $binaryChanged) {
    Write-ProofLine "closeRunningTarget" "skipped: target already current"
}
elseif ($runningTargetProcesses.Count -gt 0 -and $AllowRunningTarget) {
    Write-ProofLine "closeRunningTarget" "skipped: -AllowRunningTarget"
}

if (-not $binaryChanged) {
    . $syncDesktopRouting
    . $decideDesktopRestart
    if ($null -ne $publishTransaction) {
        Complete-CodexRuntimeBundleTransaction -Transaction $publishTransaction -Committed ([ref]$publishCommitted)
    }
    Exit-CodexUserActivationMutex -Mutex $userActivationMutex
    $userActivationMutex = $null
    Write-ProofLine "replace" "skipped: target already current"
    Write-ProofLine "targetSha256" $targetBeforeSha256
    Write-ProofLine "codeModeHostTargetSha256" $codeModeHostTargetBeforeSha256
    if ($null -eq $sourceBundle) { Write-ProofLine "ripgrepTargetSha256" $ripgrepTargetBeforeSha256 }
    Write-ProofLine "backupSha256" "<none: target already current>"
    Write-ProofLine "codeModeHostBackupSha256" "<none: target already current>"
    Write-ProofLine "restartRequired" $(if ($frontendChanged -or $desktopRoutingResult.RestartRequired) { "true" } else { "false" })

    $publishCommitted = $true
    Write-ProofLine "publishCommitted" "true"
    if ($RestartDesktop) {
        try {
            Restart-CodexDesktop -Force:$Force -LocalCliPath $targetPath -LocalCodexHome $LocalCodexHome -LocalCodexSqliteHome $LocalCodexSqliteHome
            Write-ProofLine "restartFailed" "false"
        }
        catch {
            $restartFailure = $_.Exception
            Write-ProofLine "restartFailed" "true"
            Write-Warning "Publish committed, but restarting Codex Desktop failed: $($restartFailure.Message)"
        }
    }
    if ($null -ne $restartFailure) {
        throw "Publish committed but Desktop restart failed (publishCommitted=true, restartFailed=true): $($restartFailure.Message)"
    }
    exit 0
}

$publishGateDecision = $null
if ($sourceBuildFreshnessProvenByStamp) {
    $publishGateDecision = Get-AutoSkipBuildDecision `
        -RepoRoot $repoRoot `
        -StampPath $buildStampPath `
        -Profile $Profile `
        -SourceExe $SourceExe `
        -SourceCodeModeHostExe $SourceCodeModeHostExe
    Write-ProofLine "sourceBuildStampPublishGate" "runtime bundle: $($publishGateDecision.Reason)"
    if (-not $publishGateDecision.CanSkip -or $publishGateDecision.CodexSha256 -cne $sourceSha256 -or
        $publishGateDecision.RipgrepSha256 -cne $sourceRipgrepSha256 -or
        $publishGateDecision.CodeModeHostSha256 -cne $sourceCodeModeHostSha256) {
        throw "The content-bound build stamp no longer matches the source bundle immediately before publishing the runtime bundle. Rerun $publishCommand."
    }
}
try {
    $backupPublishLock = Enter-CodexLocalPublishMutex -InstallDir $BackupDir -ResourceKind Backups
    Initialize-CodexBackupRoot -BackupDir $BackupDir
    $sourceBuildReceipt = if ($null -ne $sourceBundle) { $sourceBundle.BuildReceipt } elseif ($null -ne $publishGateDecision) {
        $publishGateDecision.BuildReceipt
    }
    $publishTransaction = New-CodexRuntimeBundleTransaction `
        -BuildReceipt $sourceBuildReceipt -BuildLease ([ref]$buildLease) `
        -JournalPath $publishTransactionJournalPath `
        -InstallDir $InstallDir `
        -Entries @(
            [pscustomobject]@{ Name = "codeModeHost"; SourcePath = $SourceCodeModeHostExe; ExpectedSha256 = $sourceCodeModeHostSha256; TargetPath = $codeModeHostTargetPath; BackupPath = $codeModeHostBackupPath; PreviousSha256 = $codeModeHostTargetBeforeSha256; HadPreviousTarget = $codeModeHostTargetExists; Changed = $codeModeHostBinaryChanged }
            if ($null -eq $sourceBundle) {
                [pscustomobject]@{ Name = "ripgrep"; SourcePath = $sourceRipgrepExe; ExpectedSha256 = $sourceRipgrepSha256; TargetPath = $ripgrepTargetPath; BackupPath = $ripgrepBackupPath; PreviousSha256 = $ripgrepTargetBeforeSha256; HadPreviousTarget = $ripgrepTargetExists; Changed = $ripgrepBinaryChanged }
            }
            [pscustomobject]@{ Name = "codex"; SourcePath = $SourceExe; ExpectedSha256 = $sourceSha256; TargetPath = $targetPath; BackupPath = $backupPath; PreviousSha256 = $targetBeforeSha256; HadPreviousTarget = $targetExists; Changed = $codexBinaryChanged }
        )
    Activate-CodexRuntimeBundleTransaction -Transaction $publishTransaction

    $targetVersionLines = @(Get-VersionProofLines -Path $targetPath -TimeoutMilliseconds 10000 -Attempts 2)
    Write-VersionProofLinesBlock -Prefix "target" -VersionLines $targetVersionLines
    if (-not (Test-VersionProofAvailable -VersionLines $targetVersionLines)) {
        throw "Published Codex binary failed --version verification: $($targetVersionLines[0])"
    }
    if ($null -ne $sourceBundle) {
        Assert-SourceBundleVersion -VersionLines $targetVersionLines -ExpectedVersion $sourceBundle.Version
    }
    Write-ProofLine "postPublishVerify" "version ok"
    foreach ($entry in $publishTransaction.Entries) {
        if ($entry.BackupSha256 -and (Get-FileSha256 -Path $entry.BackupPath) -cne $entry.BackupSha256) {
            throw "Published backup no longer has the verified old generation bytes: $($entry.BackupPath)"
        }
    }
    $targetSha256 = Get-FileSha256 $targetPath
    $codeModeHostTargetSha256 = Get-FileSha256 $codeModeHostTargetPath
    if (-not [string]::Equals(
            $sourceSha256,
            $targetSha256,
            [System.StringComparison]::OrdinalIgnoreCase
        )) {
        throw "Published Codex binary failed SHA-256 verification."
    }
    Write-ProofLine "codexPostPublishVerify" "sha256 ok"
    if (-not [string]::Equals(
            $sourceCodeModeHostSha256,
            $codeModeHostTargetSha256,
            [System.StringComparison]::OrdinalIgnoreCase
        )) {
        throw "Published code-mode host failed SHA-256 verification."
    }
    Write-ProofLine "codeModeHostPostPublishVerify" "sha256 ok"
    if ($null -eq $sourceBundle) {
        $ripgrepTargetSha256 = Get-FileSha256 $ripgrepTargetPath
        if ($ripgrepTargetSha256 -cne $sourceRipgrepSha256) {
            throw "Published search helper failed SHA-256 verification."
        }
        Write-ProofLine "ripgrepTargetSha256" $ripgrepTargetSha256
        if ($ripgrepBinaryChanged -and $ripgrepTargetExists) {
            Write-ProofLine "ripgrepBackupSha256" ($publishTransaction.Entries | Where-Object Name -eq "ripgrep").BackupSha256
            Write-ProofLine "ripgrepRollbackCommand" "Copy-Item -LiteralPath `"$ripgrepBackupPath`" -Destination `"$ripgrepTargetPath`" -Force"
        }
    }
    if ($null -ne $sourceBuildReceipt) {
        $targetReceiptSha256 = Get-FileSha256 (Join-Path $InstallDir "build-receipt.json")
        if ($targetReceiptSha256 -cne $sourceBuildReceipt.Sha256) {
            throw "Published build receipt failed SHA-256 verification."
        }
        Write-ProofLine "targetBuildReceiptSha256" $targetReceiptSha256
    }
    Write-ProofLine "targetSha256" $targetSha256
    Write-ProofLine "codeModeHostTargetSha256" $codeModeHostTargetSha256
    if (-not $codexBinaryChanged) {
        Write-ProofLine "backupSha256" "<none: target already current>"
    }
    elseif (-not $targetExists) {
        Write-ProofLine "backupSha256" "<none: target missing>"
    }
    else {
        Write-ProofLine "backupSha256" ($publishTransaction.Entries | Where-Object Name -eq "codex").BackupSha256
        Write-ProofLine "rollbackCommand" "Copy-Item -LiteralPath `"$backupPath`" -Destination `"$targetPath`" -Force"
    }
    if (-not $codeModeHostBinaryChanged) {
        Write-ProofLine "codeModeHostBackupSha256" "<none: target already current>"
    }
    elseif (-not $codeModeHostTargetExists) {
        Write-ProofLine "codeModeHostBackupSha256" "<none: target missing>"
    }
    else {
        Write-ProofLine "codeModeHostBackupSha256" ($publishTransaction.Entries | Where-Object Name -eq "codeModeHost").BackupSha256
        Write-ProofLine "codeModeHostRollbackCommand" "Copy-Item -LiteralPath `"$codeModeHostBackupPath`" -Destination `"$codeModeHostTargetPath`" -Force"
    }
    # The target passed native version and digest checks. Join any permanent
    # route change to the still-uncommitted bundle before Desktop can restart.
    . $syncDesktopRouting
    . $decideDesktopRestart
    Write-ProofLine "restartRequired" "true"
    Write-ProofLine "restart" "Restart Codex Desktop from the Start menu or desktopAppLaunchCommand; do not launch targetPath directly."

    Complete-CodexRuntimeBundleTransaction -Transaction $publishTransaction -Committed ([ref]$publishCommitted)
    Exit-CodexUserActivationMutex -Mutex $userActivationMutex
    $userActivationMutex = $null
}
catch {
    Write-ProofLine "rollback" "requested: $($_.Exception.Message)"
    throw
}

$publishCommitted = $true
Write-ProofLine "publishCommitted" "true"
if ($RestartDesktop) {
    try {
        Restart-CodexDesktop -Force:$Force -LocalCliPath $targetPath -LocalCodexHome $LocalCodexHome -LocalCodexSqliteHome $LocalCodexSqliteHome
        Write-ProofLine "restartFailed" "false"
    }
    catch {
        $restartFailure = $_.Exception
        Write-ProofLine "restartFailed" "true"
        Write-Warning "Publish committed, but restarting Codex Desktop failed: $($restartFailure.Message)"
    }
}

$protectedBackupPath = if ($targetExists) { $backupPath } else { $null }
$protectedCodeModeHostBackupPath = if ($codeModeHostTargetExists) { $codeModeHostBackupPath } else { $null }
$backupPruneSpecs = @(
    @{ ArtifactName = "codex"; ProtectedPath = $protectedBackupPath },
    @{ ArtifactName = "codex-code-mode-host"; ProtectedPath = $protectedCodeModeHostBackupPath }
)
if ($ripgrepBinaryChanged) {
    $backupPruneSpecs += @{ ArtifactName = "codex-rg"; ProtectedPath = $ripgrepBackupPath }
}
foreach ($backupPruneSpec in $backupPruneSpecs) {
    try {
        Remove-OldCodexBackups `
            -BackupDir $BackupDir `
            -ArtifactName $backupPruneSpec.ArtifactName `
            -ProtectedPath $backupPruneSpec.ProtectedPath
    }
    catch {
        Write-Warning "Publish committed; could not prune old $($backupPruneSpec.ArtifactName) backups: $($_.Exception.Message)"
    }
}

if (-not $Concise -or $VerbosePreference -eq "Continue") {
    Write-Output "Restart Codex Desktop from the Start menu or run: $(Get-CodexDesktopLaunchCommand)"
    $publishedNames = if ($null -eq $sourceBundle) { "codex.exe, codex-code-mode-host.exe and codex-rg.exe" } else { "codex.exe and codex-code-mode-host.exe" }
    Write-Output "Published $publishedNames as one local runtime bundle."
    Write-Output "Do not launch targetPath directly; it is the CLI/TUI payload and opens a terminal."
}
elseif (-not $RestartDesktop) {
    Write-Output "Published local runtime bundle. Restart Codex Desktop to use it."
}
if ($null -ne $restartFailure) {
    throw "Publish committed but Desktop restart failed (publishCommitted=true, restartFailed=true): $($restartFailure.Message)"
}
}
catch {
    $publishError = $_.Exception
    $rollbackFailures = [System.Collections.Generic.List[string]]::new()
    if (-not $publishCommitted) {
        if ($null -ne $publishTransaction -and (Test-Path -LiteralPath $publishTransactionJournalPath -PathType Leaf)) {
            try {
                $routingRecord = if ($null -ne $userActivationMutex) {
                    $record = Read-CodexDesktopRoutingJournal
                    if ($null -ne $record -and $record.TransactionId -ceq $publishTransaction.TransactionId) { $record }
                }
                [void](Recover-CodexRuntimeBundleTransaction -JournalPath $publishTransactionJournalPath -DesktopRouting $routingRecord -Force:$Force)
            }
            catch { $rollbackFailures.Add("Transaction recovery: $($_.Exception.Message)") }
        }
        if ($null -ne $desktopRoutingSnapshot) {
            try {
                Restore-DesktopEnvironmentRouting -Snapshot $desktopRoutingSnapshot -SkipPath:($DesktopCliEnvironmentTarget -eq "User")
            }
            catch { $rollbackFailures.Add("Process routing rollback: $($_.Exception.Message)") }
        }
    }
    if ($rollbackFailures.Count -gt 0) {
        throw "Publish failed: $($publishError.Message). $($rollbackFailures -join '; ')"
    }
    throw $publishError
}
finally {
    try { Exit-CodexUserActivationMutex -Mutex $userActivationMutex }
    finally {
        try { Exit-CodexLocalPublishMutex -Lock $backupPublishLock }
        finally {
            try { Exit-CodexLocalPublishMutex -Lock $desktopPublishLock }
            finally { Exit-CodexLocalPublishMutex -Lock $publishLock }
        }
    }
}

} finally {
    if ($null -ne $buildLease) { $buildLease.Dispose() }
}
