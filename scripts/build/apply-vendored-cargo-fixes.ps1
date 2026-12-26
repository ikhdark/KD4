# Apply guarded KD4 overlays to the privately staged upstream Cargo source.
#Requires -Version 7.1
param(
    [Parameter(Mandatory)]
    [string]$Source
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$Source = [IO.Path]::TrimEndingDirectorySeparator([IO.Path]::GetFullPath($Source))
if (([IO.File]::GetAttributes($Source) -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
    throw "Refusing to patch a Cargo source root that is a reparse point: $Source"
}

# These are required build inputs, not optional overrides. Scope is limited to
# production files in the verified, newly extracted upstream checkout.
$overlays = @(
    'cli-registry.json'
    'compiler.json'
    'config.json'
    'credentials.json'
    'fix-and-cache.json'
    'operations.json'
    'registry-transport.json'
    'timing.json'
    'utility-crates.json'
    'unicode-cfg.json'
    'diagnostics.json'
    'source-correctness.json'
    'artifacts.json'
    'commands.json'
    'graph.json'
    'manifest.json'
    'measurement.json'
    'output.json'
    'build-script.json'
    'paths.json'
    'probes.json'
    'queue.json'
    'resolver.json'
    'settings.json'
    'shared.json'
    'sources.json'
    'observation.json'
    'performance.json'
    'freshness.json'
    'scheduling.json'
    'process-events.json'
    'invalidation.json'
)
$utf8 = [Text.UTF8Encoding]::new($false, $true)
$files = [Collections.Generic.Dictionary[string,object]]::new([StringComparer]::OrdinalIgnoreCase)
foreach ($name in $overlays) {
    $overlay = Join-Path $PSScriptRoot "cargo-fixes/$name"
    $items = ConvertFrom-Json -InputObject ([IO.File]::ReadAllText($overlay, $utf8)) -AsHashtable -NoEnumerate
    if ($items -isnot [array] -or $items.Length -eq 0) {
        throw "Expected a non-empty Cargo source overlay: $overlay"
    }
    foreach ($item in $items) {
        $relative = $item.path
        if ($relative -isnot [string] -or $relative -cnotmatch '\A(?:Cargo\.lock|crates/cargo-platform/Cargo\.toml|build\.rs|src/compiler/timings/timings\.js|crates/crates-io/lib\.rs|(?:src|(?:crates|credential)/[a-z0-9_-]+/src)/(?:[a-z0-9_-]+/)*[a-z0-9_-]+\.rs)\z' -or
                $relative -cmatch '(?:\A|/)(?:tests?|testdata|testsupport|fixtures|templates)(?:/|\.rs\z)') {
            throw "Invalid production source path in ${overlay}: $relative"
        }
        if ($item.sha256 -isnot [string] -or $item.sha256 -cnotmatch '\A[a-f0-9]{64}\z' -or
                $item.edits -isnot [array] -or $item.edits.Length -eq 0) {
            throw "Invalid source guard or empty edits in ${overlay}: $relative"
        }

        if (!$files.ContainsKey($relative)) {
            $file = Join-Path $Source $relative
            $dir = $file
            while ($dir -cne $Source) {
                if (([IO.File]::GetAttributes($dir) -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                    throw "Refusing to patch Cargo reparse point: $dir"
                }
                $dir = [IO.Path]::GetDirectoryName($dir)
            }
            $bytes = [IO.File]::ReadAllBytes($file)
            $files.Add($relative, @{
                Path = $file
                Hash = [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($bytes))
                Text = $utf8.GetString($bytes)
            })
        }
        $entry = $files[$relative]
        if ($entry.Hash -ne $item.sha256) {
            throw "Upstream Cargo source guard mismatch in ${overlay}: $relative"
        }
        foreach ($edit in $item.edits) {
            if ($edit.old -isnot [string] -or $edit.old.Length -eq 0 -or
                    $edit.new -isnot [string] -or $edit.old -ceq $edit.new) {
                throw "Invalid exact Cargo source edit in ${overlay}: $relative"
            }
            $index = $entry.Text.IndexOf($edit.old, [StringComparison]::Ordinal)
            if ($index -lt 0 -or $entry.Text.IndexOf($edit.old, $index + 1, [StringComparison]::Ordinal) -ge 0) {
                throw "Cargo source edit does not match exactly once in ${overlay}: $relative"
            }
            $entry.Text = $entry.Text.Remove($index, $edit.old.Length).Insert($index, $edit.new)
        }
    }
}
# Do not write anything until every required overlay and exact edit has matched.
# src/util/mod.rs and its ancestors passed the guarded overlay checks above.
# This production-only module does not replace an upstream file.
$module = [IO.File]::ReadAllBytes((Join-Path $PSScriptRoot 'cargo-fixes/kd4_observation.rs'))
$dest = [IO.File]::Open((Join-Path $Source 'src/util/kd4_observation.rs'), 'CreateNew', 'Write', 'None')
try { $dest.Write($module) } finally { $dest.Dispose() }
foreach ($entry in $files.Values) {
    $stream = [IO.File]::Open($entry.Path, 'Open', 'ReadWrite', 'None')
    try {
        if ([Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($stream)) -cne $entry.Hash) {
            throw "Staged Cargo source changed before write: $($entry.Path)"
        }
        $bytes = $utf8.GetBytes($entry.Text)
        $stream.Position = 0
        $stream.Write($bytes)
        $stream.SetLength($bytes.Length)
    } finally {
        $stream.Dispose()
    }
}
Write-Host ('Applied local Cargo fixes: {0} overlays, {1} source files' -f $overlays.Length, $files.Count)
