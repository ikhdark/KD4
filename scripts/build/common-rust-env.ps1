# CODEX_SCCACHE_CACHE_SIZE overrides this default for sccache-perf and
# sccache-enabled local publishing. Direct Just and package compiler
# environments do not apply this cache size.
$script:CodexRustSccacheCacheSizeDefault = "80G"


function Get-CodexRustSccacheBaseDir {
    param(
        [string]$RepoRoot
    )

    return [System.IO.Path]::GetFullPath($RepoRoot)
}

function Get-CodexRustSccacheCacheSize {
    $override = $env:CODEX_SCCACHE_CACHE_SIZE
    if (-not [string]::IsNullOrWhiteSpace($override)) {
        return $override.Trim()
    }
    return $script:CodexRustSccacheCacheSizeDefault
}

function Set-CodexRustSccacheEnvironment {
    param(
        [string]$RepoRoot
    )

    $env:SCCACHE_BASEDIRS = Get-CodexRustSccacheBaseDir -RepoRoot $RepoRoot
    $env:SCCACHE_CACHE_SIZE = Get-CodexRustSccacheCacheSize
}

function Get-CodexRustProcessEnvironmentSnapshot {
    param([string[]]$Names)

    # Enumerate instead of looking up each value: older .NET can return null
    # for an existing Win32 variable whose value is empty. Use case-insensitive
    # entries because a Windows process can inherit a differently cased key.
    $snapshot = @{}
    foreach ($name in $Names) { $snapshot[$name] = $null }
    foreach ($entry in [Environment]::GetEnvironmentVariables("Process").GetEnumerator()) {
        if ($snapshot.ContainsKey($entry.Key)) { $snapshot[$entry.Key] = $entry.Value }
    }
    return $snapshot
}

function Set-CodexRustEmptyProcessEnvironmentVariable {
    param([string]$Name)

    # PowerShell/.NET before 7.5 removes a variable that is assigned an empty
    # value. Cargo needs a real empty value, so use the Win32 API there.
    if ($PSVersionTable.PSVersion -ge [version]"7.5") {
        Set-Item -Path "Env:$Name" -Value ""
        return
    }
    if (-not ("CodexRust.NativeEnvironment" -as [type])) {
        Add-Type -TypeDefinition @'
using System.Runtime.InteropServices;
namespace CodexRust {
    public static class NativeEnvironment {
        [DllImport("kernel32.dll", EntryPoint = "SetEnvironmentVariableW", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
        [return: MarshalAs(UnmanagedType.Bool)]
        public static extern bool Set(string name, string value);
    }
}
'@
    }
    if (-not [CodexRust.NativeEnvironment]::Set($Name, "")) {
        throw [ComponentModel.Win32Exception]::new([Runtime.InteropServices.Marshal]::GetLastWin32Error())
    }
}

function Restore-CodexRustProcessEnvironment {
    param([hashtable]$Snapshot)

    $current = Get-CodexRustProcessEnvironmentSnapshot -Names @($Snapshot.Keys)
    foreach ($name in $Snapshot.Keys) {
        $value = $Snapshot[$name]
        if ($value -ceq $current[$name]) { continue }
        try {
            if ($null -eq $value) {
                [Environment]::SetEnvironmentVariable($name, [NullString]::Value, "Process")
            }
            elseif ($value -ceq "" -and $PSVersionTable.PSVersion -lt [version]"7.5") {
                Set-CodexRustEmptyProcessEnvironmentVariable -Name $name
            }
            else {
                [Environment]::SetEnvironmentVariable($name, $value, "Process")
            }
        }
        catch {
            Write-Warning "Could not restore process environment variable '${name}': $($_.Exception.Message)" -WarningAction Continue
        }
    }
}

function Set-CodexRustDirectCompilerEnvironment {
    foreach ($name in @("RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER")) {
        $value = [Environment]::GetEnvironmentVariable($name, "Process")
        if ($null -eq $value) {
            $value = [Environment]::GetEnvironmentVariable("CARGO_BUILD_$name", "Process")
        }
        if ($null -eq $value -or [IO.Path]::GetFileNameWithoutExtension($value) -ieq "sccache") {
            # An empty override also disables Cargo's configured wrapper.
            Set-CodexRustEmptyProcessEnvironmentVariable -Name $name
        }
    }
}

function ConvertTo-CodexRustByteSize {
    param(
        [string]$Value
    )

    if ([string]::IsNullOrWhiteSpace($Value) -or $Value -notmatch "^\s*(\d+(?:\.\d+)?)\s*([KMGTPE]?)(?:i?B)?\s*$") {
        return $null
    }

    $number = [decimal]0
    if (-not [decimal]::TryParse(
            $matches[1],
            [Globalization.NumberStyles]::AllowDecimalPoint,
            [Globalization.CultureInfo]::InvariantCulture,
            [ref]$number
        )) {
        return $null
    }
    $multipliers = @{
        "" = [decimal]1
        "K" = [decimal]1024
        "M" = [decimal]1048576
        "G" = [decimal]1073741824
        "T" = [decimal]1099511627776
        "P" = [decimal]1125899906842624
        "E" = [decimal]1152921504606846976
    }
    $multiplier = $multipliers[$matches[2].ToUpperInvariant()]
    # Reject out-of-range counts before multiplication can overflow Decimal.
    if ($number -gt ([decimal][int64]::MaxValue / $multiplier)) {
        return $null
    }
    $bytes = $number * $multiplier
    if ($bytes -ne [decimal]::Truncate($bytes) -or $bytes -gt [int64]::MaxValue) {
        return $null
    }
    return [int64]$bytes
}

function Get-CodexRustSccacheStatsMaxCacheSize {
    param(
        [string[]]$Stats
    )

    foreach ($line in $Stats) {
        if ($line -match "^Max cache size\s+(.+)$") {
            return $matches[1].Trim()
        }
    }
    return $null
}

function Test-CodexRustSccacheCacheSize {
    param(
        [string]$Actual,
        [string]$Expected
    )

    $expectedBytes = ConvertTo-CodexRustByteSize -Value $Expected
    $actualBytes = ConvertTo-CodexRustByteSize -Value $Actual
    if ($null -eq $expectedBytes -or $null -eq $actualBytes) {
        # Unknown formats should not bounce a shared server on every lane run.
        return $true
    }
    return $actualBytes -eq $expectedBytes
}

function Ensure-CodexRustSccacheServer {
    param(
        [string]$RepoRoot
    )

    # Legacy publisher entrypoint: direct compilation must not contact or
    # auto-start the shared cache, even to query statistics.
    Set-CodexRustDirectCompilerEnvironment
}

function Get-CodexRustCargoPath {
    # Use the installed dispatcher, not cargo-real.exe: the dispatcher applies
    # Rustup's toolchain selection even when the caller has an older PATH.
    $programFiles = if ($env:ProgramW6432) { $env:ProgramW6432 } else {
        [Environment]::GetFolderPath("ProgramFiles")
    }
    if ($programFiles) {
        $dispatcher = Join-Path $programFiles "KD4 Cargo\cargo.exe"
        if (Test-Path -LiteralPath $dispatcher -PathType Leaf) {
            return $dispatcher
        }
    }

    $application = Get-Command cargo -CommandType Application -ErrorAction SilentlyContinue |
        Select-Object -First 1
    if ($null -ne $application) { return $application.Path }
}

function Get-CodexRustLldLinkPath {
    $lldLink = Get-Command lld-link -ErrorAction SilentlyContinue
    if ($null -ne $lldLink) {
        return $lldLink.Source
    }

    $candidateRoots = @()
    if (-not [string]::IsNullOrWhiteSpace($env:SCOOP)) {
        $candidateRoots += $env:SCOOP
    }
    if (-not [string]::IsNullOrWhiteSpace($env:USERPROFILE)) {
        $candidateRoots += (Join-Path $env:USERPROFILE "scoop")
    }

    foreach ($root in @($candidateRoots | Select-Object -Unique)) {
        $scoopLldLink = Join-Path $root "apps\llvm\current\bin\lld-link.exe"
        if (Test-Path -LiteralPath $scoopLldLink -PathType Leaf) {
            return $scoopLldLink
        }
    }

    $programFilesLldLink = "C:\Program Files\LLVM\bin\lld-link.exe"
    if (Test-Path -LiteralPath $programFilesLldLink -PathType Leaf) {
        return $programFilesLldLink
    }

    return $null
}

function Set-CodexRustMsvcLinkerEnvironment {
    $envNames = @(
        "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER",
        "CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_LINKER"
    )
    $missingEnvNames = @($envNames | Where-Object {
            [string]::IsNullOrWhiteSpace([System.Environment]::GetEnvironmentVariable($_, "Process"))
        })
    if ($missingEnvNames.Count -eq 0) {
        return
    }

    $lldLink = Get-CodexRustLldLinkPath
    if (-not [string]::IsNullOrWhiteSpace($lldLink)) {
        foreach ($envName in $missingEnvNames) {
            Set-Item -Path "Env:$envName" -Value $lldLink
        }
    }
}

function Test-CargoProgram {
    param(
        [string]$Value
    )

    if ([string]::IsNullOrWhiteSpace($Value)) {
        return $false
    }
    $leaf = [System.IO.Path]::GetFileNameWithoutExtension($Value)
    return $leaf -eq "cargo"
}

function Get-CargoSubcommandIndex {
    param(
        [string[]]$CommandArgs,
        [int]$StartIndex = 1,
        [string[]]$GlobalOptionsWithValue = @("--color", "--config", "-C", "-Z")
    )

    if ($CommandArgs.Count -lt 2 -or -not (Test-CargoProgram -Value $CommandArgs[0])) {
        return -1
    }

    $index = $StartIndex
    if ($index -eq 1 -and $index -lt $CommandArgs.Count -and $CommandArgs[$index].StartsWith("+")) {
        $index += 1
    }

    while ($index -lt $CommandArgs.Count) {
        $arg = $CommandArgs[$index]
        if ($arg -eq "--") {
            return -1
        }
        if (-not $arg.StartsWith("-")) {
            return $index
        }

        $optionName = ($arg -split "=", 2)[0]
        if ($GlobalOptionsWithValue -ccontains $optionName -and $arg -notmatch "=") {
            if ($index + 1 -ge $CommandArgs.Count) {
                throw "Cargo option $arg requires a value."
            }
            $index += 2
        }
        else {
            $index += 1
        }
    }

    return -1
}

function Assert-CargoTargetDirMatchesLane {
    param(
        [string]$Candidate,
        [string]$TargetDir,
        [string]$WorkingDir = (Get-Location -PSProvider FileSystem).ProviderPath
    )

    if ([string]::IsNullOrWhiteSpace($Candidate)) {
        throw "Cargo --target-dir requires a non-empty path."
    }
    try {
        # Cargo joins a relative --target-dir onto its working directory,
        # which PowerShell takes from the current location; GetFullPath alone
        # would resolve against the unrelated process directory.
        $candidatePath = [System.IO.Path]::GetFullPath([System.IO.Path]::Combine($WorkingDir, $Candidate)).TrimEnd('\', '/')
        $lanePath = [System.IO.Path]::GetFullPath($TargetDir).TrimEnd('\', '/')
    }
    catch {
        throw "Cargo --target-dir '$Candidate' is not a valid path: $($_.Exception.Message)"
    }
    if (-not [string]::Equals($candidatePath, $lanePath, [StringComparison]::OrdinalIgnoreCase)) {
        throw "Cargo --target-dir '$Candidate' does not match reserved lane target '$TargetDir'."
    }
}

function Invoke-CargoLaneArgumentRewrite {
    param(
        [string[]]$CommandArgs,
        [string]$TargetDir,
        [switch]$PinBuildDirectory
    )

    # Use the same shell/argv rules as run-lane. JSON through stdin preserves
    # embedded TOML quotes and empty arguments in Windows PowerShell 5.1.
    $python = Get-Command python -CommandType Application -ErrorAction Stop | Select-Object -First 1
    $request = @{
        command = @($CommandArgs)
        targetDir = $TargetDir
        workingDir = (Get-Location -PSProvider FileSystem).ProviderPath
    }
    $payload = ConvertTo-Json -InputObject $request -Compress
    $OutputEncoding = [Text.UTF8Encoding]::new($false)
    $rewriteOptions = @(if (-not $PinBuildDirectory) { "--target-only" })
    $response = $payload | & $python.Source -X utf8 -I -B (Join-Path $PSScriptRoot "rust_build_status.py") rewrite-lane-command @rewriteOptions
    if ($LASTEXITCODE -ne 0) { throw "Could not pin Cargo arguments to the reserved lane." }
    $decoded = ConvertFrom-Json -InputObject ([string]$response)
    return @($decoded.command)
}

function Test-CargoTargetDirArgumentPresent {
    param(
        [string[]]$CommandArgs,
        [int]$StartIndex,
        [string]$TargetDir
    )

    $present = $false
    for ($i = $StartIndex; $i -lt $CommandArgs.Count; $i++) {
        $arg = $CommandArgs[$i]
        if ($arg -eq "--") {
            break
        }
        if ($arg -eq "--target-dir") {
            if (($i + 1) -ge $CommandArgs.Count -or $CommandArgs[$i + 1] -eq "--") {
                throw "Cargo --target-dir requires a path value."
            }
            if (-not [string]::IsNullOrWhiteSpace($TargetDir)) {
                Assert-CargoTargetDirMatchesLane -Candidate $CommandArgs[$i + 1] -TargetDir $TargetDir
            }
            $present = $true
            $i++
            continue
        }
        if ($arg.StartsWith("--target-dir=", [StringComparison]::Ordinal)) {
            if (-not [string]::IsNullOrWhiteSpace($TargetDir)) {
                Assert-CargoTargetDirMatchesLane -Candidate $arg.Substring("--target-dir=".Length) -TargetDir $TargetDir
            }
            $present = $true
        }
    }
    return $present
}

# sccache hashes CARGO_* environment variables into its rustc cache key, so
# exporting a per-lane CARGO_TARGET_DIR forces a full cache miss in every
# fresh lane. Passing the lane as a --target-dir argument right after the
# cargo subcommand keeps dependency builds shareable across lanes.
function Add-CargoTargetDirArgument {
    param(
        [string[]]$CommandArgs,
        [string]$TargetDir,
        [switch]$PinBuildDirectory
    )

    if ($PinBuildDirectory -and $CommandArgs.Count -gt 1) {
        return Invoke-CargoLaneArgumentRewrite -CommandArgs $CommandArgs -TargetDir $TargetDir -PinBuildDirectory
    }

    if ($CommandArgs.Count -ge 4 -and [IO.Path]::GetFileNameWithoutExtension($CommandArgs[0]) -eq "rustup" -and $CommandArgs[1] -eq "run") {
        $cargoIndex = if ($CommandArgs[2] -eq "--install") { 4 } else { 3 }
        if ($cargoIndex -lt $CommandArgs.Count -and (Test-CargoProgram -Value $CommandArgs[$cargoIndex])) {
            return @(@($CommandArgs | Select-Object -First $cargoIndex) + @(Add-CargoTargetDirArgument -CommandArgs @($CommandArgs | Select-Object -Skip $cargoIndex) -TargetDir $TargetDir))
        }
    }
    if ($CommandArgs.Count -lt 2 -or -not (Test-CargoProgram -Value $CommandArgs[0])) {
        return $CommandArgs
    }

    $subcommandIndex = Get-CargoSubcommandIndex -CommandArgs $CommandArgs
    if ($subcommandIndex -lt 0) {
        return $CommandArgs
    }

    $buildCommands = @(
        "b", "c", "t", "r", "d", "clean", "rustdoc", "package", "install", "publish",
        "bench",
        "build",
        "check",
        "clippy",
        "doc",
        "fix",
        "llvm-cov",
        "run",
        "rustc",
        "test"
    )
    $subcommand = $CommandArgs[$subcommandIndex]
    if ($subcommand -eq "watch") {
        return Invoke-CargoLaneArgumentRewrite -CommandArgs $CommandArgs -TargetDir $TargetDir
    }
    if ($subcommand -eq "nextest") {
        $nextestCommandIndex = Get-CargoSubcommandIndex -CommandArgs $CommandArgs -StartIndex ($subcommandIndex + 1) -GlobalOptionsWithValue @("--color", "--manifest-path", "--config-file", "--user-config-file", "--tool-config-file", "-P", "--profile")
        if ($nextestCommandIndex -lt 0) {
            return $CommandArgs
        }
        if ($CommandArgs[$nextestCommandIndex] -notin @("archive", "run", "r", "list", "bench", "b")) {
            if ($CommandArgs[$nextestCommandIndex] -in @("help", "show-config", "self")) {
                return $CommandArgs
            }
            throw "Unsupported Cargo nextest command in a reserved lane."
        }
        if (Test-CargoTargetDirArgumentPresent -CommandArgs $CommandArgs -StartIndex ($nextestCommandIndex + 1) -TargetDir $TargetDir) {
            return $CommandArgs
        }
        return @(
            @($CommandArgs | Select-Object -First ($nextestCommandIndex + 1)) +
            @("--target-dir", $TargetDir) +
            @($CommandArgs | Select-Object -Skip ($nextestCommandIndex + 1))
        )
    }
    if ($subcommand -notin $buildCommands) {
        if ($subcommand -in @("add", "remove", "rm", "fetch", "fmt", "generate-lockfile", "locate-project", "login", "logout", "metadata", "new", "init", "owner", "search", "tree", "update", "vendor", "verify-project", "version", "help", "report", "read-manifest", "uninstall", "info")) {
            return $CommandArgs
        }
        throw "Unsupported Cargo command '$subcommand' in a reserved lane; use an explicit build command."
    }
    if (Test-CargoTargetDirArgumentPresent -CommandArgs $CommandArgs -StartIndex ($subcommandIndex + 1) -TargetDir $TargetDir) {
        return $CommandArgs
    }

    return @(
        @($CommandArgs | Select-Object -First ($subcommandIndex + 1)) +
        @("--target-dir", $TargetDir) +
        @($CommandArgs | Select-Object -Skip ($subcommandIndex + 1))
    )
}
