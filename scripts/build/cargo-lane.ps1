Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"
$CargoLanesRootMarkerName = ".codex-cargo-lanes-root"
$CargoLanesRootMarkerContent = "codex-kd cargo lanes root v1"

. (Join-Path $PSScriptRoot "common-rust-env.ps1")

function Test-CargoLaneCommandToken {
    param(
        [string]$Value
    )

    if ([string]::IsNullOrWhiteSpace($Value)) {
        return $false
    }
    if ($Value -match "[\\/]") {
        return $true
    }

    $leaf = [System.IO.Path]::GetFileNameWithoutExtension($Value)
    return $leaf -in @("cargo", "just", "rustup", "powershell", "pwsh")
}

# Mirror rust_build_status._safe_lane_name for every lane that reaches the
# filesystem, explicit or derived. The character class is case-sensitive:
# PowerShell's default matching admits non-ASCII letters such as U+212A.
function Assert-CargoLaneName {
    param(
        [string]$Lane
    )

    if ($Lane -cnotmatch "^[A-Za-z0-9_.-]+\z") {
        throw "Lane '$Lane' contains unsupported characters."
    }
    if ($Lane -match "\.trash-\d{17}$") {
        throw "Lane names ending in a trash timestamp are reserved for cleanup."
    }
    if ($Lane -match "^\.+$") {
        # Pure-dot names pass the character filter but Windows path
        # normalization can collapse them to a parent directory, escaping lane
        # isolation.
        throw "Lane '$Lane' is not a valid lane name."
    }
}

function Parse-CargoLaneArguments {
    param(
        [object[]]$RawArgs
    )

    $parsedLane = $null
    $parsedLanesRoot = $null
    $parsedIsolateCargoHome = $false
    $parsedFetch = $false
    $allowColdOverflow = $false
    $warmWaitSeconds = 0.0
    $maintenanceOnly = $false
    $commandStart = $RawArgs.Count

    for ($i = 0; $i -lt $RawArgs.Count; $i++) {
        $arg = [string]$RawArgs[$i]
        if ($arg -eq "--") {
            $commandStart = $i + 1
            break
        }
        if ($arg -eq "-Lane") {
            $i++
            if ($i -ge $RawArgs.Count) {
                throw "-Lane requires a value."
            }
            $parsedLane = [string]$RawArgs[$i]
            if ($parsedLane.StartsWith("-", [StringComparison]::Ordinal)) {
                throw "-Lane requires a value that does not start with '-'."
            }
            continue
        }
        if ($arg.StartsWith("-Lane:", [StringComparison]::OrdinalIgnoreCase)) {
            $parsedLane = $arg.Substring("-Lane:".Length)
            continue
        }
        if ($arg -eq "-LanesRoot") {
            $i++
            if ($i -ge $RawArgs.Count) {
                throw "-LanesRoot requires a value."
            }
            $parsedLanesRoot = [string]$RawArgs[$i]
            continue
        }
        if ($arg.StartsWith("-LanesRoot:", [StringComparison]::OrdinalIgnoreCase)) {
            $parsedLanesRoot = $arg.Substring("-LanesRoot:".Length)
            continue
        }
        if ($arg -eq "-IsolateCargoHome") {
            $parsedIsolateCargoHome = $true
            continue
        }
        if ($arg -eq "-Fetch") {
            $parsedFetch = $true
            continue
        }
        if ($arg -eq "-AllowColdOverflow") {
            $allowColdOverflow = $true
            continue
        }
        if ($arg -eq "-WarmWaitSeconds") {
            $i++
            if ($i -ge $RawArgs.Count -or -not [double]::TryParse(
                [string]$RawArgs[$i], [Globalization.NumberStyles]::Float,
                [Globalization.CultureInfo]::InvariantCulture, [ref]$warmWaitSeconds
            ) -or $warmWaitSeconds -lt 0 -or [double]::IsInfinity($warmWaitSeconds) -or [double]::IsNaN($warmWaitSeconds)) {
                throw "-WarmWaitSeconds requires a finite nonnegative number."
            }
            continue
        }
        if ($arg -eq "-MaintenanceOnly") {
            $maintenanceOnly = $true
            continue
        }
        if ($null -eq $parsedLane -and -not $arg.StartsWith("-", [StringComparison]::Ordinal)) {
            if (Test-CargoLaneCommandToken -Value $arg) {
                throw "First positional argument '$arg' looks like a command. Pass -Lane <name> before the command."
            }
            $parsedLane = $arg
            continue
        }
        $commandStart = $i
        break
    }

    if ([string]::IsNullOrWhiteSpace($parsedLane)) {
        throw "-Lane is required."
    }
    if ($parsedLane.StartsWith("-", [StringComparison]::Ordinal)) {
        throw "-Lane requires a value that does not start with '-'."
    }
    Assert-CargoLaneName -Lane $parsedLane

    return [pscustomobject]@{
        Lane = $parsedLane
        LanesRoot = $parsedLanesRoot
        IsolateCargoHome = $parsedIsolateCargoHome
        Fetch = $parsedFetch
        AllowColdOverflow = $allowColdOverflow
        WarmWaitSeconds = $warmWaitSeconds
        MaintenanceOnly = $maintenanceOnly
        Command = @($RawArgs | Select-Object -Skip $commandStart)
    }
}

$parsedArgs = Parse-CargoLaneArguments -RawArgs $args
$Lane = $parsedArgs.Lane
$LanesRoot = $parsedArgs.LanesRoot
$IsolateCargoHome = [bool]$parsedArgs.IsolateCargoHome
$Fetch = [bool]$parsedArgs.Fetch
$Command = @($parsedArgs.Command)

function Get-RepoRoot {
    return [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot "../.."))
}

function Get-NormalizedCargoLanePath {
    param(
        [string]$Path
    )

    $trimChars = [char[]]@(
        [System.IO.Path]::DirectorySeparatorChar,
        [System.IO.Path]::AltDirectorySeparatorChar
    )
    return [System.IO.Path]::GetFullPath($Path).TrimEnd($trimChars)
}

function Test-CargoLanesRootMarker {
    param(
        [string]$LanesRoot
    )

    $markerPath = Join-Path $LanesRoot $CargoLanesRootMarkerName
    if (-not (Test-Path -LiteralPath $markerPath -PathType Leaf)) {
        return $false
    }
    try {
        $marker = Get-Item -LiteralPath $markerPath -Force
        if (($marker.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            return $false
        }
        return [IO.File]::ReadAllText($markerPath).Trim() -ceq $CargoLanesRootMarkerContent
    }
    catch {
        return $false
    }
}

function Test-CargoLanesRootReparsePoint {
    param(
        [string]$LanesRoot
    )

    $component = $LanesRoot
    while (-not [string]::IsNullOrEmpty($component)) {
        if (Test-Path -LiteralPath $component) {
            $rootItem = Get-Item -LiteralPath $component -Force -ErrorAction Stop
            if (($rootItem.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                return $true
            }
        }
        $component = [IO.Path]::GetDirectoryName($component)
    }
    return $false
}

function Test-CargoLanesRootForPrune {
    param(
        [string]$RepoRoot,
        [string]$LanesRoot
    )

    if (-not (Test-Path -LiteralPath $LanesRoot -PathType Container)) {
        return $false
    }
    if (Test-CargoLanesRootReparsePoint -LanesRoot $LanesRoot) {
        return $false
    }
    $defaultLanesRoot = Join-Path $RepoRoot "codex-rs\target\lanes"
    if ((Get-NormalizedCargoLanePath $LanesRoot) -ieq (Get-NormalizedCargoLanePath $defaultLanesRoot)) {
        return $true
    }
    return Test-CargoLanesRootMarker -LanesRoot $LanesRoot
}

function Initialize-CargoLanesRoot {
    param(
        [string]$RepoRoot,
        [string]$LanesRoot
    )

    # Share root admission and its initialization lock with the Python owner.
    $python = Get-Command python -CommandType Application -ErrorAction Stop | Select-Object -First 1
    & $python.Source -X utf8 -I -B (Join-Path $PSScriptRoot "rust_build_status.py") initialize-lanes --repo-root $RepoRoot --lanes-root $LanesRoot
    if ($LASTEXITCODE -ne 0) {
        throw "Cargo lanes root initialization failed: $LanesRoot"
    }
}

function Test-SccacheWrapper {
    param(
        [string]$Value
    )

    if ([string]::IsNullOrWhiteSpace($Value)) {
        return $false
    }
    if ($Value -in @("sccache", "sccache.exe")) {
        return $true
    }
    $leaf = Split-Path -Leaf $Value
    return $leaf -in @("sccache", "sccache.exe")
}

function Enable-SccacheEnvironment {
    param(
        [string]$RepoRoot
    )

    # Legacy internal name retained for existing callers.
    Set-CodexRustDirectCompilerEnvironment
}

function ConvertTo-SafeLaneName {
    param(
        [string]$Value
    )

    $safe = ([string]$Value -creplace "[^A-Za-z0-9_.-]", "-").Trim("-")
    if ([string]::IsNullOrWhiteSpace($safe)) {
        return "auto"
    }
    return $safe
}


function Get-AffinityLaneBase {
    param(
        [string[]]$CommandArgs
    )

    # One owner for Cargo/Nextest profiles, separators, wrappers and watch.
    # JSON stdin preserves each argument through Windows PowerShell 5.1.
    $python = Get-Command python -CommandType Application -ErrorAction Stop | Select-Object -First 1
    $payload = ConvertTo-Json -InputObject @($CommandArgs) -Compress
    $OutputEncoding = [Text.UTF8Encoding]::new($false)
    $result = $payload | & $python.Source -X utf8 -I -B (Join-Path $PSScriptRoot "rust_build_status.py") lane-affinity
    if ($LASTEXITCODE -ne 0) { throw "Could not resolve Cargo lane affinity." }
    $lane = ([string]$result).Trim()
    Assert-CargoLaneName -Lane $lane
    return $lane
}

function Get-ActiveCargoLaneNames {
    param(
        [string]$LanesRoot
    )

    if (-not [string]::IsNullOrWhiteSpace($env:CODEX_CARGO_LANE_ACTIVE_NAMES)) {
        return @($env:CODEX_CARGO_LANE_ACTIVE_NAMES -split "[,;\s]+" | Where-Object {
                -not [string]::IsNullOrWhiteSpace($_)
            } | ForEach-Object { ConvertTo-SafeLaneName $_ })
    }

    $names = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::OrdinalIgnoreCase)
    if (Test-Path -LiteralPath $LanesRoot -PathType Container) {
        foreach ($lane in @(Get-ChildItem -LiteralPath $LanesRoot -Directory -ErrorAction SilentlyContinue)) {
            if (($lane.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) { continue }
            if ((Test-CargoLockBusy -TargetDir $lane.FullName) -or (Test-LaneActiveLockBusy -TargetDir $lane.FullName)) {
                [void]$names.Add((ConvertTo-SafeLaneName $lane.Name))
            }
        }
    }

    # Rootless command-line text cannot establish ownership of these lanes.
    # Reservation rechecks actual locks; Python diagnostics retain unresolved
    # process ownership as uncertainty rather than matching a foreign basename.
    return @($names)
}

function Test-V8GnSourceLink {
    param([IO.DirectoryInfo]$Entry)

    if ($Entry.Name -cne 'gn_root' -or $Entry.LinkType -ne 'SymbolicLink') { return $false }
    $link = [string]$Entry.Target
    if ($link -notmatch '(?i)(?:^[A-Z]:\\|^\\\\).*\\registry\\src\\[\w.-]+-[a-f0-9]{16}\\v8-\d+\.\d+\.\d+(?:[-+][\w.-]+)?$') {
        return $false
    }
    foreach ($name in @('gn_out', '.fingerprint', 'deps')) {
        $sibling = Get-Item -LiteralPath (Join-Path $Entry.Parent.FullName $name) -Force -ErrorAction Stop
        if (-not $sibling.PSIsContainer -or ($sibling.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            return $false
        }
    }
    return $true
}

function Test-CargoLockBusy {
    param(
        [string]$TargetDir,
        [switch]$ForAdmission
    )

    if (-not (Test-Path -LiteralPath $TargetDir -PathType Container)) {
        return $false
    }
    try {
        if (Test-ExclusiveLaneFileBusy -TargetDir $TargetDir -LockFileName ".rust-test-runner.lock") { return $true }
        $cargoLocks = @(".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock")
        foreach ($lock in $cargoLocks) {
            if (Test-ExclusiveLaneFileBusy -TargetDir $TargetDir -LockFileName $lock) { return $true }
        }
        foreach ($child in Get-ChildItem -LiteralPath $TargetDir -Directory -Force -ErrorAction Stop) {
            if (($child.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) { return $true }
            foreach ($lock in $cargoLocks) {
                if (Test-ExclusiveLaneFileBusy -TargetDir $child.FullName -LockFileName $lock) { return $true }
            }
            foreach ($profile in Get-ChildItem -LiteralPath $child.FullName -Directory -Force -ErrorAction Stop) {
                if (($profile.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                    if ($ForAdmission -and (Test-V8GnSourceLink -Entry $profile)) { continue }
                    return $true
                }
                foreach ($lock in $cargoLocks) {
                    if (Test-ExclusiveLaneFileBusy -TargetDir $profile.FullName -LockFileName $lock) { return $true }
                }
            }
        }
    }
    catch { return $true }
    return $false
}

function Test-LaneActiveLockBusy {
    param(
        [string]$TargetDir
    )

    return Test-ExclusiveLaneFileBusy -TargetDir $TargetDir -LockFileName ".lane-active.lock"
}

function Test-ExclusiveLaneFileBusy {
    param(
        [string]$TargetDir,
        [string]$LockFileName
    )

    $lockPath = Join-Path $TargetDir $LockFileName
    if (-not (Test-Path -LiteralPath $lockPath -PathType Leaf)) {
        return $false
    }

    $stream = $null
    try {
        # Probe like rust_build_status.py: share the handle and test the
        # byte-range lock. An exclusive open makes a Cargo build that is just
        # starting in this lane fail with a sharing violation (os error 32).
        $stream = [System.IO.File]::Open(
            $lockPath,
            [System.IO.FileMode]::Open,
            [System.IO.FileAccess]::ReadWrite,
            ([System.IO.FileShare]::ReadWrite -bor [System.IO.FileShare]::Delete)
        )
        $stream.Lock(0, 1)
        $stream.Unlock(0, 1)
        return $false
    }
    catch [System.IO.IOException] {
        if (Test-IsCargoLaneLockContention -Exception $_.Exception) {
            return $true
        }
        throw
    }
    finally {
        if ($null -ne $stream) {
            $stream.Dispose()
        }
    }
}

function Test-IsCargoLaneLockContention {
    param(
        [System.IO.IOException]$Exception
    )

    $nativeCode = $Exception.HResult -band 0xFFFF
    return $nativeCode -eq 32 -or $nativeCode -eq 33
}

function Get-EnvIntValue {
    param(
        [string]$Name,
        [int]$DefaultValue,
        [int]$MinimumValue
    )

    $raw = [Environment]::GetEnvironmentVariable($Name)
    if ([string]::IsNullOrWhiteSpace($raw)) {
        return $DefaultValue
    }

    $parsed = 0
    if (-not [int]::TryParse($raw, [ref]$parsed)) {
        return $DefaultValue
    }
    if ($parsed -lt $MinimumValue) {
        return $MinimumValue
    }
    return $parsed
}

function Get-EnvInt64Value {
    param(
        [string]$Name,
        [int64]$DefaultValue,
        [int64]$MinimumValue
    )

    $raw = [Environment]::GetEnvironmentVariable($Name)
    if ([string]::IsNullOrWhiteSpace($raw)) {
        return $DefaultValue
    }

    $parsed = [int64]0
    if (-not [int64]::TryParse($raw, [ref]$parsed)) {
        return $DefaultValue
    }
    if ($parsed -lt $MinimumValue) {
        return $MinimumValue
    }
    return $parsed
}

function Get-PowerShellExecutable {
    $command = Get-Command pwsh -ErrorAction SilentlyContinue
    if ($null -ne $command) {
        return $command.Source
    }
    $command = Get-Command powershell -ErrorAction SilentlyContinue
    if ($null -ne $command) {
        return $command.Source
    }
    return $null
}

function Write-CargoLaneTrashCleanupLog {
    param(
        [string]$LogPath,
        [string]$Message
    )

    try {
        $timestamp = [DateTime]::UtcNow.ToString("o", [Globalization.CultureInfo]::InvariantCulture)
        Add-Content -LiteralPath $LogPath -Encoding UTF8 -Value "[$timestamp] $Message" -ErrorAction SilentlyContinue
    }
    catch {
        return
    }
}

function Start-CargoLaneTrashCleanup {
    param(
        [string]$LanesRoot,
        [switch]$Prune
    )

    if ($env:CODEX_CARGO_LANE_DISABLE_BACKGROUND_DELETE -eq "1") {
        return
    }
    if (-not (Test-Path -LiteralPath $LanesRoot -PathType Container)) {
        return
    }

    $firstTrash = @(Get-ChildItem -LiteralPath $LanesRoot -Directory -Filter "*.trash-*" -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -match "\.trash-\d{17}$" } |
        Select-Object -First 1)
    if (-not $Prune -and $firstTrash.Count -eq 0) {
        return
    }

    $shell = Get-PowerShellExecutable
    $logPath = Join-Path $LanesRoot ".trash-cleanup.log"
    if ([string]::IsNullOrWhiteSpace($shell)) {
        Write-CargoLaneTrashCleanupLog -LogPath $logPath -Message "failed to start trash cleanup worker: PowerShell executable not found"
        return
    }

    $workerPath = Join-Path $PSScriptRoot "cargo-lane-trash-cleanup.ps1"
    if (-not (Test-Path -LiteralPath $workerPath -PathType Leaf)) {
        Write-CargoLaneTrashCleanupLog -LogPath $logPath -Message "failed to start trash cleanup worker: worker script not found"
        return
    }

    . (Join-Path $PSScriptRoot "cargo-lane-launch-lease.ps1")
    $launchToken = Invoke-CargoMaintenanceLaunchLease -LanesRoot $LanesRoot
    if ([string]::IsNullOrEmpty($launchToken)) { return }

    try {
        # Start-Process joins -ArgumentList with spaces without quoting under
        # Windows PowerShell 5.1, so paths containing spaces must be quoted
        # explicitly or the worker's parameters are split and never bind.
        $workerArgs = @(
            "-NoLogo",
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            ('"{0}"' -f $workerPath),
            "-LanesRoot",
            ('"{0}"' -f $LanesRoot),
            "-LaunchToken", $launchToken
        )
        if ($Prune) { $workerArgs += "-Prune" }
        Start-Process -FilePath $shell -WindowStyle Hidden -ArgumentList $workerArgs | Out-Null
    }
    catch {
        [void](Invoke-CargoMaintenanceLaunchLease -LanesRoot $LanesRoot -ReleaseToken $launchToken)
        Write-CargoLaneTrashCleanupLog -LogPath $logPath -Message ("failed to start trash cleanup worker: {0}" -f $_.Exception.Message)
    }
}
function Invoke-CargoLanePrune {
    param(
        [string]$RepoRoot,
        [string]$LanesRoot,
        [string[]]$ActiveNames,
        [string[]]$ExcludedNames = @(),
        [switch]$Force
    )

    if (-not (Test-Path -LiteralPath $LanesRoot -PathType Container)) {
        return
    }
    if (-not (Test-CargoLanesRootForPrune -RepoRoot $RepoRoot -LanesRoot $LanesRoot)) {
        Write-Warning "Skipping Cargo lane pruning for unrecognized lanes root '$LanesRoot'; custom roots must be new, empty, or contain $CargoLanesRootMarkerName."
        return
    }

    Start-CargoLaneTrashCleanup -LanesRoot $LanesRoot

    $intervalHours = Get-EnvIntValue -Name "CODEX_CARGO_LANE_GC_INTERVAL_HOURS" -DefaultValue 1 -MinimumValue 0
    $stampPath = Join-Path $LanesRoot ".gc-stamp"
    if (-not $Force -and $intervalHours -gt 0 -and (Test-Path -LiteralPath $stampPath -PathType Leaf)) {
        $stampAge = (Get-Date) - (Get-Item -LiteralPath $stampPath).LastWriteTime
        if ($stampAge.TotalHours -lt $intervalHours) {
            return
        }
    }

    # Share the Python entrypoint's nonblocking maintenance lock. Keep the
    # coordination lock free while disk accounting scans the target tree.
    $gcStream = $null
    try {
        try {
            $gcStream = [IO.File]::Open((Join-Path $LanesRoot ".lane-gc.lock"), [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None)
        }
        catch [IO.IOException] {
            if (Test-IsCargoLaneLockContention -Exception $_.Exception) { return }
            throw
        }
        if (-not $Force -and $intervalHours -gt 0 -and (Test-Path -LiteralPath $stampPath -PathType Leaf)) {
            $stampAge = (Get-Date) - (Get-Item -LiteralPath $stampPath).LastWriteTime
            if ($stampAge.TotalHours -lt $intervalHours) { return }
        }
        $retryStampPath = Join-Path $LanesRoot ".gc-retry"
        if (-not $Force -and (Test-Path -LiteralPath $retryStampPath -PathType Leaf)) {
            $retryAge = (Get-Date) - (Get-Item -LiteralPath $retryStampPath).LastWriteTime
            if ($retryAge.TotalSeconds -lt 60) { return }
        }

        $maxAgeDays = Get-EnvIntValue -Name "CODEX_CARGO_LANE_MAX_AGE_DAYS" -DefaultValue 7 -MinimumValue 1
        # Preserve the automatic retention default independently of the lane cap.
        $keepWarmPerBase = Get-EnvIntValue -Name "CODEX_CARGO_LANE_MAX_ACTIVE_PER_BASE" -DefaultValue 2 -MinimumValue 1
        $maxLaneBytes = Get-EnvInt64Value -Name "CODEX_CARGO_LANE_MAX_LANE_BYTES" -DefaultValue 0 -MinimumValue 0
        # Recursive disk accounting is opt-in on the build path. Use target-prune
        # with aggregate limits for explicit disk maintenance.
        $maxTotalLaneBytes = Get-EnvInt64Value -Name "CODEX_CARGO_LANE_MAX_TOTAL_BYTES" -DefaultValue 0 -MinimumValue 0
        $maxTotalTargetBytes = Get-EnvInt64Value -Name "CODEX_CARGO_TARGET_MAX_TOTAL_BYTES" -DefaultValue 0 -MinimumValue 0
        $maxLaneArgs = @()
        if ($maxLaneBytes -gt 0) {
            $maxLaneArgs = @("--max-lane-bytes", ([string]$maxLaneBytes))
        }
        $maxTotalLaneArgs = @()
        if ($maxTotalLaneBytes -gt 0) {
            $maxTotalLaneArgs = @("--max-total-lane-bytes", ([string]$maxTotalLaneBytes))
        }
        $maxTotalTargetArgs = @()
        if ($maxTotalTargetBytes -gt 0) {
            $maxTotalTargetArgs = @("--max-total-target-bytes", ([string]$maxTotalTargetBytes))
        }

        $active = [System.Collections.Generic.List[string]]::new()
        foreach ($name in @($ActiveNames + $ExcludedNames)) {
            if (-not [string]::IsNullOrWhiteSpace($name)) {
                [void]$active.Add($name)
            }
        }

        $previousActiveNames = $env:CODEX_CARGO_LANE_ACTIVE_NAMES
        $previousLanesRoot = $env:CODEX_CARGO_LANES_ROOT
        $env:CODEX_CARGO_LANE_ACTIVE_NAMES = ($active | Select-Object -Unique) -join ";"
        $env:CODEX_CARGO_LANES_ROOT = $LanesRoot
        $pruneSucceeded = $false
        $pruneFailure = $null
        try {
            $scriptPath = Join-Path $RepoRoot "scripts\build\rust_build_status.py"
            $python = Get-Command python -ErrorAction SilentlyContinue
            if ($null -eq $python) {
                $pruneFailure = "python executable was not found"
            }
            else {
                $global:LASTEXITCODE = $null
                & $python.Source $scriptPath prune --skip-disk-report --keep-warm-per-base $keepWarmPerBase --max-age-days $maxAgeDays @maxLaneArgs @maxTotalLaneArgs @maxTotalTargetArgs | Out-Null
                $pruneSucceeded = $LASTEXITCODE -eq 0
                if (-not $pruneSucceeded) {
                    $pruneFailure = "prune command exited with code $LASTEXITCODE"
                }
            }
        }
        catch {
            $pruneFailure = $_.Exception.Message
        }
        finally {
            $env:CODEX_CARGO_LANE_ACTIVE_NAMES = $previousActiveNames
            $env:CODEX_CARGO_LANES_ROOT = $previousLanesRoot
        }
        if ($pruneSucceeded) {
            [IO.File]::WriteAllText($stampPath, (Get-Date).ToUniversalTime().ToString("o"))
            if (Test-Path -LiteralPath $retryStampPath) {
                Remove-Item -LiteralPath $retryStampPath -Force
            }
        }
        else {
            [IO.File]::WriteAllText($retryStampPath, (Get-Date).ToUniversalTime().ToString("o"))
            $detail = if ([string]::IsNullOrWhiteSpace($pruneFailure)) { "" } else { " ($pruneFailure)" }
            Write-Warning "Cargo lane pruning failed$detail; leaving the GC stamp unchanged; maintenance can retry after 60 seconds."
        }
        # Pruning may leave a uniquely renamed tree when Windows still has a file
        # open. Start the deferred worker again after the rename phase.
        Start-CargoLaneTrashCleanup -LanesRoot $LanesRoot
    }
    finally {
        if ($null -ne $gcStream) { $gcStream.Dispose() }
    }
}

function Get-CargoLaneLastUsed {
    param([System.IO.DirectoryInfo]$Lane)

    $stamp = Join-Path $Lane.FullName ".lane-last-used"
    if (Test-Path -LiteralPath $stamp -PathType Leaf) {
        return (Get-Item -LiteralPath $stamp -Force).LastWriteTimeUtc
    }
    $newest = $Lane.LastWriteTimeUtc
    foreach ($child in Get-ChildItem -LiteralPath $Lane.FullName -Force -ErrorAction SilentlyContinue) {
        if ($child.LastWriteTimeUtc -gt $newest) { $newest = $child.LastWriteTimeUtc }
    }
    return $newest
}

function Test-CargoLaneWarm {
    param([string]$Target)
    if (-not (Test-Path -LiteralPath $Target -PathType Container)) { return $false }
    $direct = @(Get-ChildItem -LiteralPath $Target -Directory -ErrorAction Stop | Where-Object {
        ($_.Attributes -band [IO.FileAttributes]::ReparsePoint) -eq 0
    })
    $nested = @(foreach ($entry in $direct) {
        Get-ChildItem -LiteralPath $entry.FullName -Directory -ErrorAction SilentlyContinue | Where-Object {
            ($_.Attributes -band [IO.FileAttributes]::ReparsePoint) -eq 0
        }
    })
    foreach ($profile in ($direct + $nested)) {
        if ((Test-Path -LiteralPath (Join-Path $profile.FullName ".fingerprint") -PathType Container) -and
            (Test-Path -LiteralPath (Join-Path $profile.FullName "deps") -PathType Container) -and
            ((Test-Path -LiteralPath (Join-Path $profile.FullName "build") -PathType Container) -or
             (Test-Path -LiteralPath (Join-Path $profile.FullName "incremental") -PathType Container))) { return $true }
        if (Test-CargoBuildUnitFingerprint -ProfileDir $profile.FullName) { return $true }
    }
    return $false
}

# Newer Cargo build-dir layout (default in Cargo 1.100; codex-rs pins 1.99.1,
# which writes the older one): per-unit fingerprints live in
# build/<package>/<hash>/fingerprint, with no .fingerprint/ or deps/. Mirrors
# rust_build_status._has_build_unit_fingerprint; an unreadable tree is not warm.
function Test-CargoBuildUnitFingerprint {
    param([string]$ProfileDir)
    foreach ($package in @(Get-ChildItem -LiteralPath (Join-Path $ProfileDir "build") -Directory -ErrorAction SilentlyContinue)) {
        foreach ($unit in @(Get-ChildItem -LiteralPath $package.FullName -Directory -ErrorAction SilentlyContinue)) {
            if (Test-Path -LiteralPath (Join-Path $unit.FullName "fingerprint") -PathType Container) { return $true }
        }
    }
    return $false
}

function Try-AcquireCargoLaneReservation {
    param(
        [string]$LaneRoot,
        [string]$BaseLane,
        [switch]$AllowColdOverflow,
        [string[]]$ActiveNames = @(),
        [int]$MaxActiveLanes = 0,
        [double]$CoordinationWaitSeconds = 0
    )

    $coordinationPath = Join-Path $LaneRoot ".lane-coordination.lock"
    $coordinationStream = $null
    $coordinationDeadline = [DateTime]::UtcNow.AddSeconds($CoordinationWaitSeconds)
    $retryMilliseconds = 2
    while ($null -eq $coordinationStream) {
        try {
            $coordinationStream = [IO.File]::Open(
                $coordinationPath,
                [IO.FileMode]::OpenOrCreate,
                [IO.FileAccess]::ReadWrite,
                [IO.FileShare]::None
            )
        }
        catch [IO.IOException] {
            if (-not (Test-IsCargoLaneLockContention -Exception $_.Exception)) {
                throw
            }
            if ([DateTime]::UtcNow -ge $coordinationDeadline) {
                return $null
            }
            Start-Sleep -Milliseconds ([Math]::Max(1, [Math]::Min($retryMilliseconds, ($coordinationDeadline - [DateTime]::UtcNow).TotalMilliseconds)))
            $retryMilliseconds = [Math]::Min(20, $retryMilliseconds * 2)
        }
    }

    try {
        $active = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::OrdinalIgnoreCase)
        foreach ($name in @($ActiveNames)) {
            if (-not [string]::IsNullOrWhiteSpace($name)) {
                [void]$active.Add($name)
            }
        }

        $candidates = @()
        $candidates += @(Get-ChildItem -LiteralPath $LaneRoot -Directory -ErrorAction Stop |
                Where-Object { ($_.Attributes -band [IO.FileAttributes]::ReparsePoint) -eq 0 -and ($_.Name -eq $BaseLane -or $_.Name -match "^$([regex]::Escape($BaseLane))-\d+$") } |
                Sort-Object -Property @{ Expression = { Get-CargoLaneLastUsed -Lane $_ }; Descending = $true }, Name |
                ForEach-Object { $_.Name })
        # Classify only existing lanes. Cold fallback paths are checked lazily
        # when selected below, after all existing warm candidates.
        $warm = @{}
        foreach ($candidate in @($candidates | Select-Object -Unique)) {
            $target = Join-Path $LaneRoot $candidate
            $warm[$candidate] = -not (Test-CargoLanesRootReparsePoint -LanesRoot $target) -and (Test-CargoLaneWarm -Target $target)
        }
        $unique = @($candidates | Select-Object -Unique)
        if ($MaxActiveLanes -gt 0) {
            $inUse = 0
            foreach ($candidate in $unique) {
                $target = Join-Path $LaneRoot $candidate
                if ((Test-CargoLockBusy -TargetDir $target -ForAdmission) -or (Test-LaneActiveLockBusy -TargetDir $target)) {
                    $inUse++
                    if ($inUse -ge $MaxActiveLanes) { return $null }
                }
            }
        }
        $coldOrder = @($BaseLane) + @(2..65 | ForEach-Object { "$BaseLane-$_" })
        $candidates = @($unique | Where-Object { $warm[$_] }) + @($coldOrder | Where-Object { -not $warm[$_] })
        $busy = $false
        foreach ($candidate in @($candidates | Select-Object -Unique)) {
            if ($active.Contains($candidate)) {
                $busy = $true
                continue
            }
            $target = Join-Path $LaneRoot $candidate
            if (Test-CargoLanesRootReparsePoint -LanesRoot $target) { continue }
            # rust_build_status.py quarantines a lane whose owned process tree
            # was not confirmed stopped; never hand that lane to new work.
            if (Test-Path -LiteralPath (Join-Path $target ".lane-cleanup-unconfirmed")) { continue }
            if ($busy -and -not $warm[$candidate] -and -not $AllowColdOverflow) { return $null }
            New-Item -ItemType Directory -Force -Path $target | Out-Null
            if (Test-CargoLanesRootReparsePoint -LanesRoot $target) { continue }
            # The earlier process/lock snapshot can be stale while waiting for
            # coordination. Recheck Cargo's profile locks before reservation.
            if (Test-CargoLockBusy -TargetDir $target -ForAdmission) { $busy = $true; continue }
            $lockPath = Join-Path $target ".lane-active.lock"
            $stream = $null
            try {
                # Exclusive but inheritable: the process_owner.py that runs
                # the command co-holds the reservation until its tree is gone.
                $stream = [IO.File]::Open($lockPath, [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::ReadWrite, [IO.FileShare]::Inheritable)
                $stream.SetLength(0)
                $lockText = "pid=$PID`nlane=$candidate`nstarted=$([DateTime]::UtcNow.ToString("o", [Globalization.CultureInfo]::InvariantCulture))`n"
                $bytes = [Text.Encoding]::UTF8.GetBytes($lockText)
                $stream.Write($bytes, 0, $bytes.Length)
                $stream.Flush()
                return [pscustomobject]@{
                    Lane = $candidate
                    TargetDir = $target
                    Stream = $stream
                }
            }
            catch [IO.IOException] {
                if ($null -ne $stream) {
                    $stream.Dispose()
                }
                if (-not (Test-IsCargoLaneLockContention -Exception $_.Exception)) {
                    throw
                }
                $busy = $true
            }
            catch {
                if ($null -ne $stream) {
                    $stream.Dispose()
                }
                throw
            }
        }

        return $null
    }
    finally {
        if ($null -ne $coordinationStream) {
            $coordinationStream.Dispose()
        }
    }
}

function Acquire-CargoLaneReservation {
    param(
        [string]$LaneRoot,
        [string]$BaseLane,
        [string[]]$ActiveNames = @(),
        [switch]$AllowColdOverflow,
        [double]$WarmWaitSeconds = 0
    )
    $watch = [Diagnostics.Stopwatch]::StartNew()
    $announced = $false
    $retryMilliseconds = 10
    $maxActiveLanes = if ($AllowColdOverflow) {
        Get-EnvIntValue -Name "CODEX_CARGO_LANE_MAX_ACTIVE_PER_BASE" -DefaultValue 8 -MinimumValue 1
    } else { 0 }
    while ($true) {
        $expired = $watch.Elapsed.TotalSeconds -ge $WarmWaitSeconds
        # Match Python admission: unrelated lane probes get a one-second
        # grace, not a zero-wait failure or a fresh budget on every retry.
        $remaining = [Math]::Max(0, [Math]::Max(1, $WarmWaitSeconds) - $watch.Elapsed.TotalSeconds)
        $remaining = [Math]::Min(1, $remaining)
        $reservation = Try-AcquireCargoLaneReservation -LaneRoot $LaneRoot -BaseLane $BaseLane -ActiveNames $ActiveNames -AllowColdOverflow:($AllowColdOverflow -and $expired) -MaxActiveLanes $maxActiveLanes -CoordinationWaitSeconds $remaining
        if ($null -ne $reservation) { return $reservation }
        if ($watch.Elapsed.TotalSeconds -ge $WarmWaitSeconds) {
            return $null
        }
        if (-not $announced) {
            [Console]::Error.WriteLine("waiting up to ${WarmWaitSeconds}s for a reusable Cargo lane for '$BaseLane'")
            $announced = $true
        }
        # Try-Acquire releases coordination before sleeping: owners can finish.
        Start-Sleep -Milliseconds ([Math]::Max(1, [Math]::Min($retryMilliseconds, ($WarmWaitSeconds - $watch.Elapsed.TotalSeconds) * 1000)))
        $retryMilliseconds = [Math]::Min(50, $retryMilliseconds * 1.5)
    }
}

function Add-PathPrefix {
    param(
        [string]$Path
    )

    if (-not (Test-Path -LiteralPath $Path -PathType Container)) {
        return
    }

    $existing = @($env:PATH -split [System.IO.Path]::PathSeparator)
    if ($existing -notcontains $Path) {
        $env:PATH = "$Path$([System.IO.Path]::PathSeparator)$env:PATH"
    }
}

function Get-CargoConfigContentHash {
    param([byte[]]$Bytes)

    $sha256 = [Security.Cryptography.SHA256]::Create()
    try { return [BitConverter]::ToString($sha256.ComputeHash($Bytes)).Replace("-", "") }
    finally { $sha256.Dispose() }
}

function Get-LegacyCargoConfigInclude {
    param(
        [string]$LegacyConfig,
        [byte[]]$Bytes,
        [string]$ContentHash
    )

    # Cargo's native include requires a .toml suffix. An immutable copy beside
    # the extensionless source keeps both its relative settings and the bases
    # of nested includes intact without changing either original config file.
    $directory = [IO.Path]::GetDirectoryName($LegacyConfig)
    $include = Join-Path $directory ".codex-kd4-cargo-config-$ContentHash.toml"
    if (-not [IO.File]::Exists($include)) {
        $temporary = Join-Path $directory (".codex-kd4-config-" + [Guid]::NewGuid().ToString('N') + ".tmp")
        try {
            $file = [IO.File]::Open($temporary, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
            try { $file.Write($Bytes, 0, $Bytes.Length); $file.Flush($true) }
            finally { $file.Dispose() }
            try { [IO.File]::Move($temporary, $include) }
            catch [IO.IOException] {
                if (-not [IO.File]::Exists($include)) { throw }
            }
        }
        catch {
            throw "Cannot preserve the origin of legacy Cargo config '$LegacyConfig': $($_.Exception.Message). A writable source config directory is needed to create the native include beside this extensionless file."
        }
        finally {
            if ([IO.File]::Exists($temporary)) { [IO.File]::Delete($temporary) }
        }
    }
    $entry = Get-Item -LiteralPath $include -Force
    if (($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0 -or
        (Get-CargoConfigContentHash ([IO.File]::ReadAllBytes($include))) -cne $ContentHash) {
        throw "Refusing to use a conflicting legacy Cargo config include '$include'."
    }
    return $include
}

function Set-IsolatedCargoConfig {
    param(
        [string]$CargoHome,
        [string]$SourceCargoHome
    )

    $configPath = Join-Path $CargoHome "config.toml"
    if ([string]::IsNullOrWhiteSpace($SourceCargoHome)) {
        if ([string]::IsNullOrWhiteSpace($env:USERPROFILE)) { return $configPath }
        $SourceCargoHome = Join-Path $env:USERPROFILE ".cargo"
    }
    $SourceCargoHome = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($SourceCargoHome)
    $sourceConfig = Join-Path $SourceCargoHome "config"
    if (-not (Test-Path -LiteralPath $sourceConfig -PathType Leaf)) {
        $sourceConfig = Join-Path $SourceCargoHome "config.toml"
    }
    if ((Get-NormalizedCargoLanePath $sourceConfig) -ieq (Get-NormalizedCargoLanePath $configPath)) { return $configPath }

    $sourceBytes = $null
    $sourceHash = $null
    if (Test-Path -LiteralPath $sourceConfig -PathType Leaf) {
        $sourceBytes = [IO.File]::ReadAllBytes($sourceConfig)
        $sourceHash = Get-CargoConfigContentHash $sourceBytes
    }
    $markerPath = Join-Path $CargoHome ".codex-config-source.json"
    $previous = $null
    if (Test-Path -LiteralPath $markerPath -PathType Leaf) {
        try { $previous = Get-Content -LiteralPath $markerPath -Raw | ConvertFrom-Json }
        catch { $previous = $null }
    }
    $previousHash = if ($null -ne $previous -and $null -ne $previous.PSObject.Properties["sha256"]) { [string]$previous.sha256 } else { $null }
    $pendingHash = if ($null -ne $previous -and $null -ne $previous.PSObject.Properties["pendingSha256"]) { [string]$previous.pendingSha256 } else { $null }
    if ($pendingHash -cnotmatch '^[0-9A-F]{64}$') { $pendingHash = $null }
    $targetHash = $null
    if (Test-Path -LiteralPath $configPath -PathType Leaf) {
        $target = Get-Item -LiteralPath $configPath -Force
        $targetHash = Get-CargoConfigContentHash ([IO.File]::ReadAllBytes($configPath))
        # An old unmarked copy is safe to adopt only when it still equals its
        # source. Never overwrite a user's independently edited lane config.
        if (($target.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0 -or
            ($targetHash -cne $previousHash -and $targetHash -cne $sourceHash -and $targetHash -cne $pendingHash)) {
            Write-Warning "Preserving independently managed isolated Cargo config '$configPath'; source is '$sourceConfig'."
            return $configPath
        }
    }
    if ($null -eq $sourceBytes) {
        if ($null -ne $targetHash -and ($targetHash -ceq $previousHash -or $targetHash -ceq $pendingHash)) {
            Remove-Item -LiteralPath $configPath -Force
            Remove-Item -LiteralPath $markerPath -Force
        }
        return $configPath
    }
    $include = $sourceConfig
    if ([IO.Path]::GetExtension($sourceConfig) -cne ".toml") {
        $include = Get-LegacyCargoConfigInclude -LegacyConfig $sourceConfig -Bytes $sourceBytes -ContentHash $sourceHash
    }
    # Keep the user config at home priority, but let Cargo load each file at
    # its own origin rather than importing it as a command-line override.
    $literal = ConvertTo-Json -InputObject $include -Compress
    $sourceBytes = [Text.Encoding]::UTF8.GetBytes(("include = [{0}]`n" -f $literal))
    $sourceHash = Get-CargoConfigContentHash $sourceBytes
    if ($targetHash -ceq $sourceHash -and $previousHash -ceq $sourceHash -and $null -eq $pendingHash) { return $configPath }
    # Record both admissible owned generations before replacing the config.
    # A crash between config activation and marker settlement remains recoverable
    # even when the source changes again before the next invocation.
    $stagedConfig = Join-Path $CargoHome (".config-" + [Guid]::NewGuid().ToString('N') + '.tmp')
    $stagedMarker = Join-Path $CargoHome (".marker-" + [Guid]::NewGuid().ToString('N') + '.tmp')
    try {
        if ($targetHash -cne $sourceHash) {
            $file = [IO.File]::Open($stagedConfig, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
            try { $file.Write($sourceBytes, 0, $sourceBytes.Length); $file.Flush($true) }
            finally { $file.Dispose() }
        }
        foreach ($state in @(@{ sha256 = $targetHash; pendingSha256 = $sourceHash }, @{ sha256 = $sourceHash })) {
            $bytes = [Text.Encoding]::UTF8.GetBytes(($state | ConvertTo-Json -Compress))
            $file = [IO.File]::Open($stagedMarker, [IO.FileMode]::Create, [IO.FileAccess]::Write, [IO.FileShare]::None)
            try { $file.Write($bytes, 0, $bytes.Length); $file.Flush($true) }
            finally { $file.Dispose() }
            if ([IO.File]::Exists($markerPath)) { [IO.File]::Replace($stagedMarker, $markerPath, [NullString]::Value) }
            else { [IO.File]::Move($stagedMarker, $markerPath) }
            if ([IO.File]::Exists($stagedConfig)) {
                if ([IO.File]::Exists($configPath)) { [IO.File]::Replace($stagedConfig, $configPath, [NullString]::Value) }
                else { [IO.File]::Move($stagedConfig, $configPath) }
            }
        }
    }
    finally {
        foreach ($temporary in @($stagedConfig, $stagedMarker)) {
            if ([IO.File]::Exists($temporary)) { [IO.File]::Delete($temporary) }
        }
    }
    return $configPath
}

function Enable-SccacheForCargoHome {
    param(
        [string]$CargoHome,
        [string]$SourceCargoHome,
        [string]$RepoRoot
    )

    $null = Set-IsolatedCargoConfig -CargoHome $CargoHome -SourceCargoHome $SourceCargoHome

    Enable-SccacheEnvironment -RepoRoot $RepoRoot
}

function Enable-SccacheForLane {
    param(
        [string]$RepoRoot
    )

    Enable-SccacheEnvironment -RepoRoot $RepoRoot
}

function Get-CargoLaneOwnedCommand {
    param(
        [string]$TargetDir,
        [string]$ArgvPath,
        [string[]]$CommandArgs,
        [switch]$PrepareSccache
    )

    # Run lane work under scripts/common/process_owner.py, as rust_build_status.py
    # run-lane does: it stops the command's whole process tree when the
    # command ends or this host dies, and it inherits the reservation handle,
    # so the lane stays reserved until that tree is gone.
    $python = Get-Command python -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($null -eq $python) {
        throw "Lane commands need python for scripts\common\process_owner.py, which owns their process tree."
    }
    $command = Get-Command -Name $CommandArgs[0] -CommandType Application, ExternalScript -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($null -eq $command) {
        throw "Lane command '$($CommandArgs[0])' is not a program or script."
    }
    $owned = @($command.Source) + @($CommandArgs | Select-Object -Skip 1)
    if ($command.CommandType -eq [Management.Automation.CommandTypes]::ExternalScript) {
        $owned = @((Get-Process -Id $PID).Path, "-NoProfile", "-ExecutionPolicy", "Bypass", "-File") + $owned
    }
    $prepareArgs = @(if ($PrepareSccache) { "--prepare-sccache" })
    if ($PrepareSccache) {
        $prepareArgs += @("--cargo-resources", "--cargo-resource-no-wait", "--lane-wait-ms", $laneWaitMs.ToString("R", [Globalization.CultureInfo]::InvariantCulture))
        if ($coldBuild) { $prepareArgs += "--cargo-cold" }
    }
    # Legacy native splatting cannot carry quotes or empty argv elements.
    # Hand Python a data file instead, leaving the actual command's stdin and
    # output handles unmodified.
    $payload = ConvertTo-Json -InputObject ([string[]]$owned) -Compress
    $bytes = [Text.Encoding]::UTF8.GetBytes($payload)
    $file = [IO.File]::Open($ArgvPath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
    try { $file.Write($bytes, 0, $bytes.Length) }
    finally { $file.Dispose() }
    return @(
        $python.Source,
        (Join-Path $PSScriptRoot "../common/process_owner.py"),
        "--parent-pid",
        [string]$PID,
        "--cleanup-failed-marker",
        (Join-Path $TargetDir ".lane-cleanup-unconfirmed")
    ) + $prepareArgs + @("--command-json", $ArgvPath)
}

function Update-CargoLaneLastUsed {
    param(
        [string]$TargetDir
    )

    [IO.File]::WriteAllText(
        (Join-Path $TargetDir ".lane-last-used"),
        [DateTime]::UtcNow.ToString("o", [Globalization.CultureInfo]::InvariantCulture)
    )
}

$repoRoot = Get-RepoRoot
$rustRoot = Join-Path $repoRoot "codex-rs"
if (-not [string]::IsNullOrWhiteSpace($LanesRoot)) {
    $cargoLanesRoot = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($LanesRoot)
}
elseif (-not [string]::IsNullOrWhiteSpace($env:CODEX_CARGO_LANES_ROOT)) {
    $cargoLanesRoot = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($env:CODEX_CARGO_LANES_ROOT)
}
else {
    $cargoLanesRoot = Join-Path $rustRoot "target\lanes"
}
if ($parsedArgs.MaintenanceOnly) {
    Initialize-CargoLanesRoot -RepoRoot $repoRoot -LanesRoot $cargoLanesRoot
    Invoke-CargoLanePrune -RepoRoot $repoRoot -LanesRoot $cargoLanesRoot -ActiveNames @()
    exit 0
}
$commandArgs = @($Command)
if ($commandArgs.Count -eq 1 -and [string]::IsNullOrWhiteSpace($commandArgs[0])) {
    $commandArgs = @()
}

# Use the validated name verbatim, as rust_build_status.py does, so a lane
# names the same directory from either entrypoint.
$requestedLane = $Lane
$candidateLane = if ($requestedLane -ceq "auto") { Get-AffinityLaneBase -CommandArgs $commandArgs } else { $requestedLane }
# Match Python's source-qualified family, including default/legacy target roots.
$sha256 = [Security.Cryptography.SHA256]::Create()
try {
    $identity = (Get-NormalizedCargoLanePath $repoRoot).ToLowerInvariant()
    $sourceKey = [BitConverter]::ToString($sha256.ComputeHash([Text.Encoding]::UTF8.GetBytes($identity))).Replace('-', '').ToLowerInvariant()
}
finally { $sha256.Dispose() }
$candidateLane = "$candidateLane-ws-$sourceKey"
# Affinity names come from command text; hold them to the explicit-name rules.
Assert-CargoLaneName -Lane $candidateLane
# Run the shared preflight in the same directory as the owned Cargo command.
# Only default roots may fall back to the owner's shorter location.
$python = Get-Command python -CommandType Application -ErrorAction Stop | Select-Object -First 1
$preflightArgs = @("lane-preflight", "--repo-root", $repoRoot, "--base-lane", $candidateLane)
if (-not [string]::IsNullOrWhiteSpace($LanesRoot) -or -not [string]::IsNullOrWhiteSpace($env:CODEX_CARGO_LANES_ROOT)) {
    $preflightArgs += @("--lanes-root", $cargoLanesRoot)
}
Push-Location $rustRoot
try {
    $payload = ConvertTo-Json -InputObject ([string[]]$commandArgs) -Compress
    $OutputEncoding = [Text.UTF8Encoding]::new($false)
    $preflight = $payload | & $python.Source -X utf8 -I -B (Join-Path $PSScriptRoot "rust_build_status.py") @preflightArgs
    if ($LASTEXITCODE -ne 0) { throw "Cargo lane native-output preflight failed." }
    $cargoLanesRoot = [string](ConvertFrom-Json -InputObject $preflight)
}
finally {
    Pop-Location
}
Initialize-CargoLanesRoot -RepoRoot $repoRoot -LanesRoot $cargoLanesRoot
$activeLaneNames = @(Get-ActiveCargoLaneNames -LanesRoot $cargoLanesRoot)
$excludedLaneNames = if ([string]::IsNullOrWhiteSpace($env:CODEX_CARGO_LANE_ACTIVE_NAMES)) { @() } else { $activeLaneNames }
$previousLaneTargetDir = $env:CODEX_CARGO_LANE_TARGET_DIR
$didPushLocation = $false
# OS observations may become idle while waiting for coordination. Reservation
# rechecks their locks; only explicit administrative exclusions stay excluded.
$laneWaitWatch = [Diagnostics.Stopwatch]::StartNew()
$reservation = Acquire-CargoLaneReservation -LaneRoot $cargoLanesRoot -BaseLane $candidateLane -ActiveNames $excludedLaneNames -AllowColdOverflow:$parsedArgs.AllowColdOverflow -WarmWaitSeconds $parsedArgs.WarmWaitSeconds
$laneWaitMs = $laneWaitWatch.Elapsed.TotalMilliseconds
if ($null -eq $reservation) {
    [Console]::Error.WriteLine("Cargo lane '$candidateLane' is busy; no cold overflow was started. Required validation remains pending.")
    $status = @{
        kind = "codex_rust_admission_v1"; status = "busy"; exit_code = 75
        resource = (Join-Path $cargoLanesRoot $candidateLane); validation_status = "pending"
        executed = $false; queued = $false; automatic_retry = $false
        automatic_resume = $false; working_directory = (Get-Location).Path
        invocation = @((Get-Process -Id $PID).Path, "-NoProfile", "-File", $PSCommandPath) + @($args)
        wait_option = "-WarmWaitSeconds"; pending_command = @($commandArgs)
    }
    [Console]::Error.WriteLine(($status | ConvertTo-Json -Compress -Depth 4))
    exit 75
}
try {
    $resolvedLane = $reservation.Lane
    $targetDir = $reservation.TargetDir
    $coldBuild = -not (Test-CargoLaneWarm -Target $targetDir)
    Push-Location $rustRoot
    $didPushLocation = $true
    $commandArgs = @(Add-CargoTargetDirArgument -CommandArgs $commandArgs -TargetDir $targetDir -PinBuildDirectory)
    # Arbitrary wrappers are not shell-rewritten: they must pass this existing
    # reservation value to each nested Cargo invocation as --target-dir.
    $env:CODEX_CARGO_LANE_TARGET_DIR = $targetDir
    if ($requestedLane -cne "auto" -and $resolvedLane -ne $candidateLane) {
        Write-Warning "Requested Cargo lane '$requestedLane' is busy; using '$resolvedLane'."
    }
    Update-CargoLaneLastUsed -TargetDir $targetDir
    try {
        $stamp = Join-Path $cargoLanesRoot ".gc-stamp"
        $retry = Join-Path $cargoLanesRoot ".gc-retry"
        $interval = Get-EnvIntValue -Name "CODEX_CARGO_LANE_GC_INTERVAL_HOURS" -DefaultValue 1 -MinimumValue 0
        $due = -not (Test-Path -LiteralPath $stamp) -or ((Get-Date) - (Get-Item -LiteralPath $stamp).LastWriteTime).TotalHours -ge $interval
        $retryReady = -not (Test-Path -LiteralPath $retry) -or ((Get-Date) - (Get-Item -LiteralPath $retry).LastWriteTime).TotalSeconds -ge 60
        Start-CargoLaneTrashCleanup -LanesRoot $cargoLanesRoot -Prune:($due -and $retryReady)
    }
    catch {
        Write-Warning "Cargo lane pruning failed unexpectedly ($($_.Exception.Message)); continuing without pruning."
    }

    if ([string]::IsNullOrWhiteSpace($env:RUST_MIN_STACK)) {
        $env:RUST_MIN_STACK = "8388608"
    }

    Set-CodexRustMsvcLinkerEnvironment

    if ($IsolateCargoHome) {
        if ([string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
            throw "LOCALAPPDATA is not set. Pass a normal lane without -IsolateCargoHome."
        }

        $homeRoot = Join-Path $env:LOCALAPPDATA "cargo-lanes\codexKD"
        $originalCheckoutHome = Join-Path $homeRoot "$sourceKey\$resolvedLane"
        $defaultLanesRoot = Join-Path $rustRoot "target\lanes"
        $rootIdentity = (Get-NormalizedCargoLanePath $cargoLanesRoot)
        if ($rootIdentity -ceq (Get-NormalizedCargoLanePath $defaultLanesRoot)) {
            # Preserve the default pool's existing home and local settings.
            $cargoHome = $originalCheckoutHome
        }
        else {
            # Reservations for different physical pools do not contend. Their
            # mutable Cargo homes must not contend or replace each other's config.
            $sha256 = [Security.Cryptography.SHA256]::Create()
            try {
                $poolId = [BitConverter]::ToString($sha256.ComputeHash([Text.Encoding]::UTF8.GetBytes($rootIdentity))).Replace('-', '').ToLowerInvariant()
            }
            finally { $sha256.Dispose() }
            $cargoHome = Join-Path $homeRoot "pools\$poolId\$resolvedLane"
        }
        $previousHomes = @(Join-Path $homeRoot $resolvedLane)
        if ($cargoHome -cne $originalCheckoutHome) { $previousHomes += $originalCheckoutHome }
        foreach ($previousHome in $previousHomes) {
            if ((Test-Path -LiteralPath (Join-Path $previousHome 'config')) -or
                (Test-Path -LiteralPath (Join-Path $previousHome 'config.toml'))) {
                Write-Warning "Legacy shared Cargo home retained at '$previousHome'; review its config before migrating to '$cargoHome'."
            }
        }
        New-Item -ItemType Directory -Force -Path $cargoHome | Out-Null
        $sourceCargoHome = $env:CARGO_HOME
        $env:CARGO_HOME = $cargoHome

        if (-not [string]::IsNullOrWhiteSpace($env:USERPROFILE)) {
            Add-PathPrefix (Join-Path $env:USERPROFILE ".cargo\bin")
        }
        Enable-SccacheForCargoHome -CargoHome $cargoHome -SourceCargoHome $sourceCargoHome -RepoRoot $repoRoot
        # An independently managed isolated config can differ from the source
        # home we inspected before admission. Check the reserved pool against
        # the configuration Cargo will actually consume, without switching pools.
        if ($commandArgs.Count -gt 0) {
            $activePreflight = @("lane-preflight", "--repo-root", $repoRoot, "--base-lane", $candidateLane, "--lanes-root", $cargoLanesRoot)
            $OutputEncoding = [Text.UTF8Encoding]::new($false)
            $activePayload = ConvertTo-Json -InputObject ([string[]]$commandArgs) -Compress
            $null = $activePayload | & $python.Source -X utf8 -I -B (Join-Path $PSScriptRoot "rust_build_status.py") @activePreflight
            if ($LASTEXITCODE -ne 0) { throw "Isolated Cargo home native-output preflight failed." }
        }
    }
    else {
        Enable-SccacheForLane -RepoRoot $repoRoot
    }

    if ($Fetch) {
        $fetchArgv = Join-Path $targetDir (".lane-argv-" + [Guid]::NewGuid().ToString('N') + ".json")
        try {
            $fetch = @(Get-CargoLaneOwnedCommand -TargetDir $targetDir -ArgvPath $fetchArgv -CommandArgs @("cargo", "fetch"))
            & $fetch[0] @($fetch | Select-Object -Skip 1)
            if ($LASTEXITCODE -ne 0) {
                exit $LASTEXITCODE
            }
        }
        finally {
            Remove-Item -LiteralPath $fetchArgv -ErrorAction SilentlyContinue
        }
    }

    if ($commandArgs.Count -eq 0) {
        Write-Output "LANE=$resolvedLane"
        Write-Output "TARGET_DIR=$targetDir"
        Write-Output "RUST_MIN_STACK=$env:RUST_MIN_STACK"
        if (-not [string]::IsNullOrWhiteSpace($env:RUSTC_WRAPPER)) {
            Write-Output "RUSTC_WRAPPER=$env:RUSTC_WRAPPER"
        }
        if (-not [string]::IsNullOrWhiteSpace($env:CARGO_INCREMENTAL)) {
            Write-Output "CARGO_INCREMENTAL=$env:CARGO_INCREMENTAL"
        }
        if (-not [string]::IsNullOrWhiteSpace($env:CARGO_HOME)) {
            Write-Output "CARGO_HOME=$env:CARGO_HOME"
        }
        Write-Output "Generic package example: just cargo-lane auto cargo check -p codex-exec"
        Write-Output "Check example: just check-lane codex-core"
        exit 0
    }

    # An exported CARGO_TARGET_DIR lands in sccache's cache key even when
    # cargo itself uses --target-dir, so never export the lane and drop any
    # inherited value; cargo commands receive the lane as an argument instead.
    Remove-Item Env:CARGO_TARGET_DIR -ErrorAction SilentlyContinue
    # Invoke at script level so the command writes straight to this host's
    # output handles instead of being captured as function output.
    $commandArgv = Join-Path $targetDir (".lane-argv-" + [Guid]::NewGuid().ToString('N') + ".json")
    try {
        $owned = @(Get-CargoLaneOwnedCommand -TargetDir $targetDir -ArgvPath $commandArgv -CommandArgs $commandArgs -PrepareSccache)
        $program = $owned[0]
        $arguments = @($owned | Select-Object -Skip 1)
        & $program @arguments
        exit $LASTEXITCODE
    }
    finally {
        Remove-Item -LiteralPath $commandArgv -ErrorAction SilentlyContinue
    }
}
finally {
    try {
        Update-CargoLaneLastUsed -TargetDir $targetDir
    }
    finally {
        $env:CODEX_CARGO_LANE_TARGET_DIR = $previousLaneTargetDir
        if ($null -ne $reservation -and $null -ne $reservation.Stream) {
            $reservation.Stream.Dispose()
        }
        # Keep routine cleanup hourly-throttled; use target-prune when an
        # unusually large build requires immediate disk-budget enforcement.
        if ($didPushLocation) { Pop-Location }
    }
}
