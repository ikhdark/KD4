[CmdletBinding()]
param(
    [switch]$Check,
    [string]$ProtocPath
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$repoRoot = [System.IO.Path]::GetFullPath((Join-Path $scriptDir '../../..'))
$sourceProtoDir = Join-Path $repoRoot 'codex-rs/config/src/thread_config/proto'
$sourceProto = Join-Path $sourceProtoDir 'codex.thread_config.v1.proto'
$checkedGenerated = Join-Path $sourceProtoDir 'codex.thread_config.v1.rs'
$cargoLane = Join-Path $repoRoot 'scripts/build/rust_build_status.py'
$tempRoot = [System.IO.Path]::GetFullPath([System.IO.Path]::GetTempPath())
$tmpDir = [System.IO.Path]::GetFullPath(
    (Join-Path $tempRoot ('codex-generate-proto-' + [guid]::NewGuid().ToString('N')))
)
$protoDir = Join-Path $tmpDir 'proto'
$generated = Join-Path $protoDir 'codex.thread_config.v1.rs'
$clippyAllow = '#![allow(clippy::trivially_copy_pass_by_ref)]'
$utf8NoBom = [System.Text.UTF8Encoding]::new($false)
$originalProtoc = $env:PROTOC

function Write-NormalizedProtoIfChanged {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [switch]$AfterRustfmt
    )

    # Keep the original bytes for an exact comparison, including any BOM.
    $bytes = [System.IO.File]::ReadAllBytes($Path)
    $reader = [System.IO.StreamReader]::new([System.IO.MemoryStream]::new($bytes))
    $lines = [System.Collections.Generic.List[string]]::new()
    try {
        while ($null -ne ($line = $reader.ReadLine())) {
            $lines.Add($line)
        }
    }
    finally {
        $reader.Dispose()
    }

    if ($AfterRustfmt) {
        if ($lines.Count -ge 3 -and $lines[1] -match 'clippy::trivially_copy_pass_by_ref' -and $lines[2] -ne '') {
            $lines.Insert(2, '')
        }
    }
    else {
        if ($lines.Count -eq 0) {
            throw "generate-proto produced an empty file: $Path"
        }
        if ($lines.Count -lt 2 -or $lines[1] -notmatch 'clippy::trivially_copy_pass_by_ref') {
            $lines.Insert(1, $clippyAllow)
        }
    }

    $contents = if ($lines.Count -eq 0) {
        ''
    }
    else {
        ([string]::Join("`n", $lines) + "`n")
    }
    $normalized = $utf8NoBom.GetBytes($contents)
    if ([Convert]::ToBase64String($bytes) -cne [Convert]::ToBase64String($normalized)) {
        [System.IO.File]::WriteAllBytes($Path, $normalized)
    }
}

function Test-FilesEqual {
    param(
        [Parameter(Mandatory = $true)][string]$Left,
        [Parameter(Mandatory = $true)][string]$Right
    )

    $leftBytes = [System.IO.File]::ReadAllBytes($Left)
    $rightBytes = [System.IO.File]::ReadAllBytes($Right)
    if ($leftBytes.Length -ne $rightBytes.Length) {
        return $false
    }
    for ($i = 0; $i -lt $leftBytes.Length; $i++) {
        if ($leftBytes[$i] -ne $rightBytes[$i]) {
            return $false
        }
    }
    return $true
}

function Install-GeneratedFileAtomically {
    param(
        [Parameter(Mandatory = $true)][string]$Source,
        [Parameter(Mandatory = $true)][string]$Destination
    )

    $destinationDirectory = Split-Path -Parent $Destination
    $destinationName = Split-Path -Leaf $Destination
    $temporaryPath = Join-Path $destinationDirectory (
        ".${destinationName}." + [guid]::NewGuid().ToString('N') + '.tmp'
    )
    $backupPath = $temporaryPath + '.bak'
    try {
        [System.IO.File]::Copy($Source, $temporaryPath, $false)
        if ([System.IO.File]::Exists($Destination)) {
            [System.IO.File]::Replace($temporaryPath, $Destination, $backupPath)
        }
        else {
            [System.IO.File]::Move($temporaryPath, $Destination)
        }
    }
    finally {
        if ([System.IO.File]::Exists($temporaryPath)) {
            [System.IO.File]::Delete($temporaryPath)
        }
        if ([System.IO.File]::Exists($backupPath)) {
            [System.IO.File]::Delete($backupPath)
        }
    }
}

function Resolve-ProtocPath {
    param(
        [string]$ExplicitPath
    )

    foreach ($candidate in @($ExplicitPath, $env:PROTOC)) {
        if (-not [string]::IsNullOrWhiteSpace($candidate)) {
            $resolved = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($candidate)
            if ([System.IO.File]::Exists($resolved)) {
                return $resolved
            }
        }
    }

    $protocCommand = Get-Command protoc -CommandType Application -ErrorAction SilentlyContinue |
        Select-Object -First 1
    if ($null -ne $protocCommand) {
        $resolved = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($protocCommand.Source)
        if ([System.IO.File]::Exists($resolved)) {
            return $resolved
        }
    }

    $cargoHome = $env:CARGO_HOME
    if ([string]::IsNullOrWhiteSpace($cargoHome)) {
        $userHome = if (-not [string]::IsNullOrWhiteSpace($env:USERPROFILE)) {
            $env:USERPROFILE
        }
        else {
            $env:HOME
        }
        if (-not [string]::IsNullOrWhiteSpace($userHome)) {
            $cargoHome = Join-Path $userHome '.cargo'
        }
    }
    if (-not [string]::IsNullOrWhiteSpace($cargoHome)) {
        $vendoredPattern = Join-Path $cargoHome (
            'registry/src/*/protoc-bin-vendored-win32-*/bin/protoc.exe'
        )
        $vendored = Get-ChildItem -Path $vendoredPattern -File -ErrorAction SilentlyContinue |
            Sort-Object FullName -Descending
        foreach ($candidate in $vendored) {
            $resolved = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($candidate.FullName)
            if ([System.IO.File]::Exists($resolved)) {
                return $resolved
            }
        }
    }

    throw (
        'protoc was not found. Install Protocol Buffers, set PROTOC, or pass ' +
        '-ProtocPath <path-to-protoc.exe>.'
    )
}

function Normalize-GeneratedProto {
    param(
        [Parameter(Mandatory = $true)][string]$Path
    )

    Write-NormalizedProtoIfChanged -Path $Path

    # rustup selects the tracked toolchain from cwd, not the input filename.
    # Resolve protoc in the caller's directory before entering this scope.
    Push-Location -LiteralPath (Join-Path $repoRoot 'codex-rs')
    try {
        & rustfmt --edition 2024 $Path
        if ($LASTEXITCODE -ne 0) {
            throw "rustfmt failed with exit code $LASTEXITCODE"
        }
    }
    finally {
        Pop-Location
    }

    Write-NormalizedProtoIfChanged -Path $Path -AfterRustfmt
}

if (-not [System.IO.File]::Exists($sourceProto)) {
    throw "config proto source not found: $sourceProto"
}
if (-not [System.IO.File]::Exists($cargoLane)) {
    throw "Cargo lane runner not found: $cargoLane"
}

$resolvedProtoc = Resolve-ProtocPath -ExplicitPath $ProtocPath
$env:PROTOC = $resolvedProtoc
Write-Output "Using protoc: $resolvedProtoc"

try {
    [System.IO.Directory]::CreateDirectory($protoDir) | Out-Null
    [System.IO.File]::Copy(
        $sourceProto,
        (Join-Path $protoDir (Split-Path -Leaf $sourceProto)),
        $true
    )

    # The lane runner takes Cargo's working directory from its own.
    Push-Location -LiteralPath (Join-Path $repoRoot 'codex-rs')
    try {
        & python $cargoLane run-lane --lane auto -- cargo run -p codex-config --example generate-proto -- $protoDir
    }
    finally {
        Pop-Location
    }
    if ($LASTEXITCODE -ne 0) {
        throw "generate-proto failed with exit code $LASTEXITCODE"
    }
    if (-not [System.IO.File]::Exists($generated)) {
        throw "generate-proto did not create expected output: $generated"
    }

    Normalize-GeneratedProto -Path $generated

    $isCurrent = [System.IO.File]::Exists($checkedGenerated) -and
        (Test-FilesEqual -Left $generated -Right $checkedGenerated)
    if ($Check) {
        if (-not $isCurrent) {
            throw "Generated config proto is stale. Run: just generate-config-proto"
        }
        Write-Output "Config proto is up to date: $checkedGenerated"
    }
    elseif ($isCurrent) {
        Write-Output "Config proto is already current: $checkedGenerated"
    }
    else {
        Install-GeneratedFileAtomically -Source $generated -Destination $checkedGenerated
        Write-Output "Updated config proto: $checkedGenerated"
    }
}
finally {
    if ($null -eq $originalProtoc) {
        Remove-Item Env:PROTOC -ErrorAction SilentlyContinue
    }
    else {
        $env:PROTOC = $originalProtoc
    }
    if (-not $tmpDir.StartsWith($tempRoot, [System.StringComparison]::OrdinalIgnoreCase)) {
        throw "Refusing to clean up unexpected temporary path: $tmpDir"
    }
    if ([System.IO.Directory]::Exists($tmpDir)) {
        Remove-Item -LiteralPath $tmpDir -Recurse -Force
    }
}
