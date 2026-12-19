# Maintenance metadata must not redirect writes out of the selected root.
function Assert-CargoMaintenanceFile {
    param([string]$Path)
    try {
        $attributes = [IO.File]::GetAttributes($Path)
    } catch [IO.FileNotFoundException] { return }
    if ($attributes -band ([IO.FileAttributes]::Directory -bor [IO.FileAttributes]::ReparsePoint)) {
        throw "Refusing indirect or non-file Cargo maintenance path: $Path"
    }
}

# Shared launch-generation protocol. The worker lock remains cleanup authority.
function Invoke-CargoMaintenanceLaunchLease {
    param([string]$LanesRoot, [string]$ReleaseToken = "", [switch]$WaitForGuard)
    $guard = $null
    try {
        # Only the worker, already holding the cleanup lock, waits for
        # handoff. Launchers still make nonblocking claims and rollbacks.
        $wait = if ($WaitForGuard -and $ReleaseToken) { [Diagnostics.Stopwatch]::StartNew() }
        $guardPath = Join-Path $LanesRoot ".maintenance-launch.lock"
        Assert-CargoMaintenanceFile $guardPath
        $windows = [Environment]::OSVersion.Platform -eq [PlatformID]::Win32NT
        while ($null -eq $guard) {
            try {
                $guard = [IO.File]::Open($guardPath, [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None)
            } catch {
                $cause = $_.Exception
                while ($null -ne $cause.InnerException) { $cause = $cause.InnerException }
                # Windows exposes sharing/lock violations as Win32 codes.
                # On other hosts .NET can report file-share contention as a
                # generic IOException; bound that retry rather than guess.
                if ($null -eq $wait -or $cause -isnot [IO.IOException] -or
                    ($windows -and ($cause.HResult -band 0xffff) -notin @(32, 33)) -or
                    $wait.ElapsedMilliseconds -ge 5000) { throw }
                Start-Sleep -Milliseconds 50
            }
        }
        $path = Join-Path $LanesRoot ".maintenance-launch.json"
        Assert-CargoMaintenanceFile $path
        $current = $null
        if (Test-Path -LiteralPath $path) {
            try {
                # ConvertFrom-Json can unwrap a singleton array; the shared
                # launcher protocol requires an object with exact field names.
                $json = [IO.File]::ReadAllText($path)
                if (-not $json.TrimStart().StartsWith("{")) { throw "invalid startup lease" }
                $current = $json | ConvertFrom-Json
                if ($null -eq $current -or $current.PSObject.Properties.Name -cnotcontains "generation" -or $current.PSObject.Properties.Name -cnotcontains "expires_at") { throw "invalid startup lease" }
                if ($current.generation -isnot [string] -or [string]::IsNullOrEmpty($current.generation) -or
                    ($current.expires_at -isnot [double] -and $current.expires_at -isnot [int] -and $current.expires_at -isnot [long] -and $current.expires_at -isnot [decimal]) -or
                    [double]::IsNaN([double]$current.expires_at) -or [double]::IsInfinity([double]$current.expires_at)) { throw "invalid startup lease fields" }
            } catch {
                if (([DateTime]::UtcNow - (Get-Item -LiteralPath $path).LastWriteTimeUtc).TotalSeconds -lt 60) { return $null }
                $current = $null
            }
        }
        if ($ReleaseToken) {
            if ($null -ne $current -and $current.generation -ceq $ReleaseToken) {
                Remove-Item -LiteralPath $path -Force -ErrorAction Stop
                return $true
            }
            return $false
        }
        $worker = $null
        try {
            $workerPath = Join-Path $LanesRoot ".cargo-lane-trash-cleanup.lock"
            Assert-CargoMaintenanceFile $workerPath
            $worker = [IO.File]::Open($workerPath, [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None)
        } catch { return $null } finally { if ($null -ne $worker) { $worker.Dispose() } }
        $now = ([DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() / 1000.0)
        if ($null -ne $current -and [double]$current.expires_at -gt $now) { return $null }
        $token = [Guid]::NewGuid().ToString()
        $record = @{ generation = $token; launcher_pid = $PID; expires_at = $now + 60 }
        [IO.File]::WriteAllText($path, ($record | ConvertTo-Json -Compress), [Text.UTF8Encoding]::new($false))
        return $token
    } catch {
        if ($WaitForGuard) { throw }
        return $null
    } finally { if ($null -ne $guard) { $guard.Dispose() } }
}
