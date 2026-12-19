[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$LanesRoot,
    [switch]$Prune,
    [string]$LaunchToken = "",
    [int]$MaxPasses = 3,
    [int]$RetryDelaySeconds = 5
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"
$cargoLanesRootMarkerName = ".codex-cargo-lanes-root"
$cargoLanesRootMarkerContent = "codex-kd cargo lanes root v1"

$root = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($LanesRoot)
if (-not (Test-Path -LiteralPath $root -PathType Container)) {
    exit 0
}
try {
    # A normal leaf below a junction still redirects deletion outside the
    # selected tree. Match the lane entrypoint's ancestor validation.
    $component = $root
    while (-not [string]::IsNullOrEmpty($component)) {
        $rootItem = Get-Item -LiteralPath $component -Force -ErrorAction Stop
        if (($rootItem.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            exit 0
        }
        $component = [IO.Path]::GetDirectoryName($component)
    }
}
catch {
    exit 0
}
$rootMarkerPath = Join-Path $root $cargoLanesRootMarkerName
if (-not (Test-Path -LiteralPath $rootMarkerPath -PathType Leaf)) {
    exit 0
}
try {
    $rootMarker = Get-Item -LiteralPath $rootMarkerPath -Force
    if (
        (($rootMarker.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) -or
        ([IO.File]::ReadAllText($rootMarkerPath).Trim() -cne $cargoLanesRootMarkerContent)
    ) {
        exit 0
    }
}
catch {
    exit 0
}
if ($MaxPasses -lt 1) {
    exit 0
}
if ($RetryDelaySeconds -lt 0) {
    $RetryDelaySeconds = 0
}

$logPath = Join-Path $root ".trash-cleanup.log"
$lockPath = Join-Path $root ".cargo-lane-trash-cleanup.lock"

function Test-IsChildPath {
    param(
        [string]$ChildPath,
        [string]$ParentPath
    )

    $trimChars = [char[]]@(
        [System.IO.Path]::DirectorySeparatorChar,
        [System.IO.Path]::AltDirectorySeparatorChar
    )
    $resolvedParent = [System.IO.Path]::GetFullPath($ParentPath).TrimEnd($trimChars)
    $resolvedChild = [System.IO.Path]::GetFullPath($ChildPath)
    $prefix = $resolvedParent + [System.IO.Path]::DirectorySeparatorChar
    return $resolvedChild.StartsWith($prefix, [System.StringComparison]::OrdinalIgnoreCase)
}

function Write-CleanupLog {
    param([string]$Message)

    try {
        $timestamp = [DateTime]::UtcNow.ToString("o", [Globalization.CultureInfo]::InvariantCulture)
        Add-Content -LiteralPath $logPath -Encoding UTF8 -Value "[$timestamp] $Message" -ErrorAction SilentlyContinue
    }
    catch {
        return
    }
}

function Get-SafeTrashDirectory {
    param([string]$CandidatePath)

    try {
        $item = Get-Item -LiteralPath $CandidatePath -Force -ErrorAction Stop
        if ($item.Name -notmatch "\.trash-\d{17}$") {
            Write-CleanupLog ("skipped path with a non-trash name: {0}" -f $item.FullName)
            return $null
        }
        if (-not $item.PSIsContainer) {
            Write-CleanupLog ("skipped non-directory trash path: {0}" -f $item.FullName)
            return $null
        }
        if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            Write-CleanupLog ("skipped reparse-point trash directory: {0}" -f $item.FullName)
            return $null
        }
        if (-not (Test-IsChildPath -ChildPath $item.FullName -ParentPath $root)) {
            Write-CleanupLog ("skipped trash directory outside lanes root: {0}" -f $item.FullName)
            return $null
        }
        $cargoLockNames = @(".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock")
        $children = @(Get-ChildItem -LiteralPath $item.FullName -Force -ErrorAction Stop)
        foreach ($child in $children) {
            if ($child.Attributes -band [IO.FileAttributes]::ReparsePoint) { return $null }
        }
        foreach ($name in @(".lane-active.lock", ".rust-test-runner.lock")) {
            $activeLock = Join-Path $item.FullName $name
            if (Test-Path -LiteralPath $activeLock) {
                $probe = [IO.File]::Open($activeLock, [IO.FileMode]::Open, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None)
                $probe.Dispose()
            }
        }
        # Match Python's deferred trash exclusions: old trash may still
        # contain published evidence or a marker for unconfirmed lane cleanup.
        foreach ($child in $children) {
            if ($child.Name -in ($cargoLockNames + @("test-runner-logs", ".lane-cleanup-unconfirmed")) -or
                $child.Name.StartsWith(".cargo-messages-", [StringComparison]::OrdinalIgnoreCase)) { return $null }
        }
        # Match Python's presence-based Cargo lock exclusion, even for idle locks.
        # Cargo lock names matter only at profile depth. Recursive removal
        # on Windows PowerShell also needs a link check below that depth.
        $pending = [Collections.Generic.Stack[IO.DirectoryInfo]]::new()
        foreach ($child in $children) {
            if (-not $child.PSIsContainer) { continue }
            $profiles = @($child) + @(foreach ($entry in $child.EnumerateFileSystemInfos()) {
                if ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) { return $null }
                if ($entry -is [IO.DirectoryInfo]) {
                    $pending.Push($entry)
                    $entry
                }
            })
            foreach ($profile in $profiles) {
                if (($profile.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) { return $null }
                foreach ($name in $cargoLockNames) {
                    foreach ($lockEntry in [IO.Directory]::EnumerateFileSystemEntries($profile.FullName, $name)) {
                        # Match the directory entry even if it is a broken link.
                        if ([IO.Path]::GetFileName($lockEntry) -eq $name) { return $null }
                    }
                }
            }
        }
        while ($pending.Count -gt 0) {
            foreach ($entry in $pending.Pop().EnumerateFileSystemInfos()) {
                if ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) { return $null }
                if ($entry -is [IO.DirectoryInfo]) { $pending.Push($entry) }
            }
        }
        return $item
    }
    catch [System.Management.Automation.ItemNotFoundException] {
        return $null
    }
    catch {
        Write-CleanupLog ("skipped unreadable trash path {0}: {1}" -f $CandidatePath, $_.Exception.Message)
        return $null
    }
}

function Get-TrashCandidates {
    # Names and age only. Safety must be proved at each deletion attempt.
    Get-ChildItem -LiteralPath $root -Force -ErrorAction Stop |
        Where-Object { $_.Name -match "\.trash-\d{17}$" } |
        Sort-Object -Property LastWriteTimeUtc
}

. (Join-Path $PSScriptRoot "cargo-lane-launch-lease.ps1")
try {
    Assert-CargoMaintenanceFile $lockPath
    Assert-CargoMaintenanceFile $logPath
}
catch { exit 0 }

$lockStream = $null
try {
    try {
        $lockStream = [IO.File]::Open($lockPath, [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None)
    }
    catch {
        $cause = $_.Exception
        while ($null -ne $cause.InnerException) { $cause = $cause.InnerException }
        if (($cause.HResult -band 0xffff) -notin @(32, 33)) {
            Write-CleanupLog ("could not acquire cleanup worker lock: {0}" -f $_.Exception.Message)
        }
        exit 0
    }

    if ($LaunchToken) {
        $accepted = Invoke-CargoMaintenanceLaunchLease -LanesRoot $root -ReleaseToken $LaunchToken -WaitForGuard
        if ($null -eq $accepted) {
            Write-CleanupLog "could not validate the maintenance launch lease; leaving trash untouched"
            exit 0
        }
        if (-not $accepted) { exit 0 }
    }

    # The launcher uses this mtime for its trash-only retry backoff.
    # A stale generation must not record an accepted maintenance pass.
    $lockStream.SetLength(0)
    $lockText = "pid=$PID`nstarted=$([DateTime]::UtcNow.ToString("o", [Globalization.CultureInfo]::InvariantCulture))`n"
    $lockBytes = [Text.Encoding]::UTF8.GetBytes($lockText)
    $lockStream.Write($lockBytes, 0, $lockBytes.Length)
    $lockStream.Flush()

    if ($Prune) {
        # The prune owner validates the root again and discovers current
        # owners under the GC protocol; it needs no formatted disk report.
        $env:CODEX_CARGO_LANE_ACTIVE_NAMES = $null
        $env:CODEX_CARGO_LANE_DISABLE_BACKGROUND_DELETE = "1"
        $python = Get-Command python -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($null -eq $python) {
            Write-CleanupLog "maintenance command failed: python executable was not found"
        }
        else {
            # PowerShell 5.1 can promote redirected native stderr to a
            # terminating error. Pruning is advisory; still check detached
            # trash even when the prune owner refused or reported a failure.
            $oldErrorActionPreference = $ErrorActionPreference
            try {
                $ErrorActionPreference = "Continue"
                $global:LASTEXITCODE = $null
                & $python.Source -X utf8 -I -B (Join-Path $PSScriptRoot "rust_build_status.py") maintain-lanes --lanes-root $root *>> $logPath
                $pruneExit = $global:LASTEXITCODE
            }
            finally {
                $ErrorActionPreference = $oldErrorActionPreference
            }
            if ($null -eq $pruneExit -or $pruneExit -ne 0) { Write-CleanupLog "maintenance command did not complete successfully (exit code '$pruneExit')" }
        }
    }

    $trashDirs = @(Get-TrashCandidates)
    for ($pass = 1; $pass -le $MaxPasses -and $trashDirs.Count -gt 0; $pass++) {
        $failedDeletes = [System.Collections.Generic.List[object]]::new()
        foreach ($trash in $trashDirs) {
            $currentTrash = Get-SafeTrashDirectory -CandidatePath $trash.FullName
            if ($null -eq $currentTrash) { continue }
            try {
                Remove-Item -LiteralPath $currentTrash.FullName -Recurse -Force -ErrorAction Stop
            }
            catch {
                $failedDeletes.Add($trash)
                Write-CleanupLog ("failed attempt {0}/{1}: {2}: {3}" -f $pass, $MaxPasses, $trash.FullName, $_.Exception.Message)
            }
        }

        # A failed removal is worth a bounded retry. Already removed or unsafe
        # candidates need no further scans in this worker.
        $trashDirs = $failedDeletes
        if ($trashDirs.Count -gt 0 -and $pass -lt $MaxPasses) {
            Start-Sleep -Seconds $RetryDelaySeconds
        }
    }
    if ($trashDirs.Count -gt 0) {
        Write-CleanupLog ("remaining failed trash deletions after cleanup worker: {0}" -f $trashDirs.Count)
    }
}
catch {
    Write-CleanupLog ("trash cleanup worker failed: {0}" -f $_.Exception.Message)
}
finally {
    if ($null -ne $lockStream) {
        $lockStream.Dispose()
        # Keep the inode/path: deleting after unlock could erase a successor's lock.
    }
}
