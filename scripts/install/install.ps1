<#
.SYNOPSIS
Install or remove the Windows standalone KD4 CLI.
.DESCRIPTION
Installation verifies release digests, stages the package under CODEX_HOME, and
exposes the selected binary on PATH. Codex releases before 0.133.0 are not
supported. Conflicts with npm, bun, or older standalone installs are handled
separately.
.PARAMETER Release
Version or latest. Defaults to CODEX_RELEASE, then latest.
.PARAMETER ReleaseRepository
GitHub owner/name. Defaults to CODEX_RELEASE_REPOSITORY, then ikhdark/KD4.
.PARAMETER Uninstall
Remove the owned installation and PATH entry. Retain the standalone root and
install.lock so concurrent installs continue to use the same lock.
#>
[CmdletBinding()]
param(
    [string]$Release = $env:CODEX_RELEASE,
    [string]$ReleaseRepository = $env:CODEX_RELEASE_REPOSITORY,
    [switch]$Uninstall
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

if ([string]::IsNullOrWhiteSpace($Release)) {
    $Release = "latest"
}
if ([string]::IsNullOrWhiteSpace($ReleaseRepository)) {
    $ReleaseRepository = "ikhdark/KD4"
}
$ReleaseRepository = $ReleaseRepository.Trim().ToLowerInvariant()
if ($ReleaseRepository -cnotmatch '\A[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?/(?!\.{1,2}\z)[A-Za-z0-9_.-]+\z') {
    throw "Invalid Codex release repository: $ReleaseRepository. Expected owner/name."
}
$ReleaseApiBase = "https://api.github.com/repos/$ReleaseRepository/releases"

$NonInteractive = $env:CODEX_NON_INTERACTIVE -match "^(?i:1|true|yes)$"
$InstallMetadataFile = "codex-install.env"
$MinimumSupportedVersion = [version]"0.133.0"

function Get-ReleaseApiUri {
    param(
        [string]$RelativePath
    )

    return "$ReleaseApiBase/$RelativePath"
}

function Write-Step {
    param(
        [string]$Message
    )

    Write-Host "==> $Message"
}

function Write-WarningStep {
    param(
        [string]$Message
    )

    Write-Warning $Message
}

function Test-PathIsEqualOrDescendant {
    param(
        [string]$CandidatePath,
        [string]$RootPath
    )

    if ([string]::IsNullOrWhiteSpace($CandidatePath) -or [string]::IsNullOrWhiteSpace($RootPath)) {
        return $false
    }

    try {
        $candidate = [IO.Path]::GetFullPath($CandidatePath).TrimEnd([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar)
        $root = [IO.Path]::GetFullPath($RootPath).TrimEnd([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar)
    } catch {
        return $false
    }

    if ($candidate.Equals($root, [System.StringComparison]::OrdinalIgnoreCase)) {
        return $true
    }

    return $candidate.StartsWith($root + [IO.Path]::DirectorySeparatorChar, [System.StringComparison]::OrdinalIgnoreCase)
}

function Prompt-YesNo {
    param(
        [string]$Prompt
    )

    if ($NonInteractive) {
        return $false
    }

    if ([Console]::IsInputRedirected -or [Console]::IsOutputRedirected) {
        return $false
    }

    $choice = Read-Host "$Prompt [y/N]"
    return $choice -match "^(?i:y(?:es)?)$"
}

function Normalize-Version {
    param(
        [string]$RawVersion
    )

    if ([string]::IsNullOrWhiteSpace($RawVersion) -or $RawVersion -eq "latest") {
        return "latest"
    }

    if ($RawVersion.StartsWith("rust-v")) {
        return $RawVersion.Substring(6)
    }

    if ($RawVersion.StartsWith("v")) {
        return $RawVersion.Substring(1)
    }

    return $RawVersion
}

function Assert-ValidReleaseVersion {
    param(
        [string]$Version
    )

    if ($Version -cne "latest" -and $Version -cnotmatch "^[0-9]+\.[0-9]+\.[0-9]+(?:-(?:alpha|beta)(?:\.[0-9]+)?)?$") {
        throw "Invalid Codex release version: $Version. Expected latest or x.y.z[-alpha[.N]|-beta[.N]]."
    }
}

function Assert-SupportedReleaseVersion {
    param(
        [string]$Version
    )

    $parts = $Version.Split("-", 2)
    $coreVersion = [version]$parts[0]
    $isPrereleaseAtMinimum = $coreVersion -eq $MinimumSupportedVersion -and $parts.Length -gt 1
    if ($coreVersion -lt $MinimumSupportedVersion -or $isPrereleaseAtMinimum) {
        throw "Unsupported Codex release version: $Version. The standalone installer supports $MinimumSupportedVersion and newer."
    }
}

function Find-ReleaseAssetMetadata {
    param(
        [string]$AssetName,
        [string]$ResolvedVersion,
        [object]$ReleaseMetadata = $null
    )

    $release = $ReleaseMetadata
    if ($null -eq $release) {
        $release = Invoke-RestMethod -Uri (Get-ReleaseApiUri -RelativePath "tags/rust-v$ResolvedVersion")
    }
    $asset = $release.assets | Where-Object { $_.name -eq $AssetName } | Select-Object -First 1
    if ($null -eq $asset) {
        return $null
    }

    $digestMatch = [regex]::Match([string]$asset.digest, "^sha256:([0-9a-fA-F]{64})$")
    if (-not $digestMatch.Success) {
        throw "Could not find SHA-256 digest for release asset $AssetName."
    }

    return [PSCustomObject]@{
        Url = $asset.browser_download_url
        Sha256 = $digestMatch.Groups[1].Value.ToLowerInvariant()
        ReleaseId = [string]$release.id
        AssetId = [string]$asset.id
    }
}

function Get-ReleaseArtifactIdentity {
    param(
        [string]$Repository,
        [object]$PackageMetadata,
        [object]$ChecksumMetadata
    )

    foreach ($metadata in @($PackageMetadata, $ChecksumMetadata)) {
        if ($metadata.ReleaseId -notmatch '\A[0-9]+\z' -or $metadata.AssetId -notmatch '\A[0-9]+\z') {
            throw 'Release metadata is missing an immutable release or asset identity.'
        }
    }
    if ($PackageMetadata.ReleaseId -cne $ChecksumMetadata.ReleaseId) {
        throw 'Release assets changed during metadata selection. Retry the install.'
    }
    $identity = @(
        'codex-release-artifact-v2', $Repository.ToLowerInvariant(),
        $PackageMetadata.ReleaseId, $PackageMetadata.AssetId, $PackageMetadata.Sha256,
        $ChecksumMetadata.AssetId, $ChecksumMetadata.Sha256
    ) -join "`n"
    $sha256 = [Security.Cryptography.SHA256]::Create()
    try {
        return ([BitConverter]::ToString($sha256.ComputeHash([Text.Encoding]::UTF8.GetBytes($identity)))).Replace('-', '').ToLowerInvariant()
    }
    finally { $sha256.Dispose() }
}


function Get-FileSha256 {
    param([string]$Path)

    $stream = [IO.File]::OpenRead($Path)
    $sha256 = [Security.Cryptography.SHA256]::Create()
    try {
        return ([BitConverter]::ToString($sha256.ComputeHash($stream))).Replace("-", "").ToLowerInvariant()
    } finally {
        $sha256.Dispose()
        $stream.Dispose()
    }
}

function Test-ArchiveDigest {
    param(
        [string]$ArchivePath,
        [string]$ExpectedDigest
    )

    $actualDigest = Get-FileSha256 -Path $ArchivePath
    if ($actualDigest -ne $ExpectedDigest) {
        throw "Downloaded Codex archive checksum did not match expected digest. Expected $ExpectedDigest but got $actualDigest."
    }
}

function Get-PackageArchiveDigest {
    param(
        [string]$ManifestPath,
        [string]$AssetName
    )

    $escapedAssetName = [regex]::Escape($AssetName)
    foreach ($line in Get-Content -LiteralPath $ManifestPath) {
        $match = [regex]::Match($line, "\A([0-9a-fA-F]{64})  ${escapedAssetName}\z")
        if ($match.Success) {
            return $match.Groups[1].Value.ToLowerInvariant()
        }
    }

    throw "Could not find SHA-256 digest for $AssetName in codex-package_SHA256SUMS."
}

function Path-Contains {
    param(
        [string]$PathValue,
        [string]$Entry
    )

    if ([string]::IsNullOrWhiteSpace($PathValue)) {
        return $false
    }

    $needle = $Entry.TrimEnd("\")
    foreach ($segment in $PathValue.Split(";", [System.StringSplitOptions]::RemoveEmptyEntries)) {
        if ($segment.TrimEnd("\") -ieq $needle) {
            return $true
        }
    }

    return $false
}

function Prepend-PathEntry {
    param(
        [string]$PathValue,
        [string]$Entry
    )

    $needle = $Entry.TrimEnd("\")
    $segments = @($Entry)
    if (-not [string]::IsNullOrWhiteSpace($PathValue)) {
        $segments += $PathValue.Split(";", [System.StringSplitOptions]::RemoveEmptyEntries) |
            Where-Object { $_.TrimEnd("\") -ine $needle }
    }

    return ($segments -join ";")
}

function Remove-PathEntry {
    param(
        [string]$PathValue,
        [string]$Entry
    )

    if ([string]::IsNullOrWhiteSpace($PathValue)) {
        return $PathValue
    }
    $needle = $Entry.TrimEnd("\")
    return (@($PathValue.Split(";", [System.StringSplitOptions]::RemoveEmptyEntries) |
        Where-Object { $_.TrimEnd("\") -ine $needle }) -join ";")
}

function Get-NativeTarCommand {
    $command = Get-Command tar.exe -CommandType Application -ErrorAction SilentlyContinue
    if ($null -eq $command -or [string]::IsNullOrWhiteSpace($command.Source)) {
        throw "The standalone installer requires Windows tar.exe, but it was not found on PATH."
    }
    return $command.Source
}

function Invoke-WithInstallLock {
    param(
        [string]$LockPath,
        [scriptblock]$Script,
        [int]$TimeoutSeconds = 120
    )

    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $LockPath) | Out-Null
    $lock = $null
    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    while ($null -eq $lock) {
        try {
            $lock = [System.IO.File]::Open(
                $LockPath,
                [System.IO.FileMode]::OpenOrCreate,
                [System.IO.FileAccess]::ReadWrite,
                [System.IO.FileShare]::None
            )
        } catch [System.IO.IOException] {
            if ([DateTime]::UtcNow -ge $deadline) {
                throw "Timed out after $TimeoutSeconds seconds waiting for the Codex install lock: $LockPath"
            }
            Start-Sleep -Milliseconds 250
        }
    }
    try {
        & $Script
    } finally {
        $lock.Dispose()
    }
}

function Remove-StaleInstallArtifacts {
    param(
        [string]$ReleasesDir
    )

    if (Test-Path -LiteralPath $ReleasesDir -PathType Container) {
        Get-ChildItem -LiteralPath $ReleasesDir -Force -Directory -Filter ".staging.*" -ErrorAction SilentlyContinue |
            Remove-Item -Recurse -Force -ErrorAction SilentlyContinue
    }
}

function Resolve-Version {
    param([ref]$ReleaseMetadata)

    $normalizedVersion = Normalize-Version -RawVersion $Release
    Assert-ValidReleaseVersion -Version $normalizedVersion
    if ($normalizedVersion -ne "latest") {
        Assert-SupportedReleaseVersion -Version $normalizedVersion
        return $normalizedVersion
    }

    $release = Invoke-RestMethod -Uri (Get-ReleaseApiUri -RelativePath "latest")
    if (-not $release.tag_name) {
        Write-Error "Failed to resolve the latest Codex release version."
        exit 1
    }

    $resolvedVersion = Normalize-Version -RawVersion $release.tag_name
    Assert-ValidReleaseVersion -Version $resolvedVersion
    Assert-SupportedReleaseVersion -Version $resolvedVersion
    if ($null -ne $ReleaseMetadata) {
        $ReleaseMetadata.Value = $release
    }
    return $resolvedVersion
}

function Get-VersionFromBinary {
    param(
        [string]$CodexPath
    )

    if (-not (Test-Path -LiteralPath $CodexPath -PathType Leaf)) {
        return $null
    }

    # Windows PowerShell 5.1 turns redirected native stderr into terminating
    # errors while $ErrorActionPreference is "Stop"; a stderr warning from a
    # healthy binary must not discard the version it printed to stdout.
    $oldErrorActionPreference = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    $versionExitCode = $null
    try {
        $versionOutput = & $CodexPath --version 2>$null
        $versionExitCode = $LASTEXITCODE
    } catch {
        return $null
    } finally {
        $ErrorActionPreference = $oldErrorActionPreference
    }

    if ($versionExitCode -ne 0) {
        return $null
    }

    $versionLine = @($versionOutput) |
        ForEach-Object { [string]$_ } |
        Where-Object { -not [string]::IsNullOrWhiteSpace($_) } |
        Select-Object -First 1
    if ([string]::IsNullOrWhiteSpace($versionLine)) {
        return $null
    }

    $versionMatch = [regex]::Match($versionLine, '([0-9][0-9A-Za-z.+-]*)$')
    if ($versionMatch.Success) {
        return $versionMatch.Groups[1].Value
    }

    return $null
}

function Get-CurrentInstalledVersion {
    param(
        [string]$StandaloneCurrentDir
    )

    $standaloneVersion = Get-VersionFromBinary -CodexPath (Join-Path $StandaloneCurrentDir "bin\codex.exe")
    if (-not [string]::IsNullOrWhiteSpace($standaloneVersion)) {
        return $standaloneVersion
    }

    $standaloneVersion = Get-VersionFromBinary -CodexPath (Join-Path $StandaloneCurrentDir "codex.exe")
    if (-not [string]::IsNullOrWhiteSpace($standaloneVersion)) {
        return $standaloneVersion
    }

    return $null
}

function Test-OldStandaloneBinLayout {
    param(
        [string]$VisibleBinDir,
        [string]$DefaultVisibleBinDir
    )

    if (-not $VisibleBinDir.Equals($DefaultVisibleBinDir, [System.StringComparison]::OrdinalIgnoreCase)) {
        return $false
    }
    if (-not (Test-Path -LiteralPath $VisibleBinDir -PathType Container)) {
        return $false
    }

    $item = Get-Item -LiteralPath $VisibleBinDir -Force
    if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
        return $false
    }

    $requiredFiles = @("codex.exe", "rg.exe")
    foreach ($fileName in $requiredFiles) {
        if (-not (Test-Path -LiteralPath (Join-Path $VisibleBinDir $fileName) -PathType Leaf)) {
            return $false
        }
    }

    $knownFiles = @(
        "codex.exe",
        "rg.exe",
        "codex-command-runner.exe",
        "codex-windows-sandbox.exe",
        "codex-windows-sandbox-setup.exe"
    )
    foreach ($child in Get-ChildItem -LiteralPath $VisibleBinDir -Force) {
        if ($child.PSIsContainer) {
            return $false
        }
        if ($knownFiles -notcontains $child.Name) {
            return $false
        }
    }

    return $true
}

function Move-OldStandaloneBinIfApproved {
    param(
        [string]$VisibleBinDir,
        [string]$DefaultVisibleBinDir
    )

    if (-not (Test-OldStandaloneBinLayout -VisibleBinDir $VisibleBinDir -DefaultVisibleBinDir $DefaultVisibleBinDir)) {
        return $null
    }

    Write-Step "We found an older Codex install at $VisibleBinDir"
    Write-WarningStep "To continue, Codex needs to update the install at this path."
    if (-not (Prompt-YesNo "Replace it with the current Codex setup now?")) {
        throw "Cannot replace older standalone install without confirmation: $VisibleBinDir"
    }

    $backupDir = "$VisibleBinDir.backup.$([DateTimeOffset]::UtcNow.ToUnixTimeSeconds()).$PID"
    Write-Step "Moving older standalone install to $backupDir"
    Move-Item -LiteralPath $VisibleBinDir -Destination $backupDir
    return $backupDir
}

function Add-JunctionSupportType {
    if (([System.Management.Automation.PSTypeName]'CodexInstaller.Junction').Type) {
        return
    }

    Add-Type -TypeDefinition @"
using System;
using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.Win32.SafeHandles;

namespace CodexInstaller
{
    public static class Junction
    {
        private const uint GENERIC_WRITE = 0x40000000;
        private const uint FILE_SHARE_READ = 0x00000001;
        private const uint FILE_SHARE_WRITE = 0x00000002;
        private const uint FILE_SHARE_DELETE = 0x00000004;
        private const uint OPEN_EXISTING = 3;
        private const uint FILE_FLAG_BACKUP_SEMANTICS = 0x02000000;
        private const uint FILE_FLAG_OPEN_REPARSE_POINT = 0x00200000;
        private const uint FSCTL_SET_REPARSE_POINT = 0x000900A4;
        private const uint IO_REPARSE_TAG_MOUNT_POINT = 0xA0000003;
        private const int HeaderLength = 20;

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        private static extern SafeFileHandle CreateFileW(
            string lpFileName,
            uint dwDesiredAccess,
            uint dwShareMode,
            IntPtr lpSecurityAttributes,
            uint dwCreationDisposition,
            uint dwFlagsAndAttributes,
            IntPtr hTemplateFile);

        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool DeviceIoControl(
            SafeFileHandle hDevice,
            uint dwIoControlCode,
            byte[] lpInBuffer,
            int nInBufferSize,
            IntPtr lpOutBuffer,
            int nOutBufferSize,
            out int lpBytesReturned,
            IntPtr lpOverlapped);

        public static void SetTarget(string linkPath, string targetPath)
        {
            string substituteName = "\\??\\" + Path.GetFullPath(targetPath);
            byte[] substituteNameBytes = Encoding.Unicode.GetBytes(substituteName);
            if (substituteNameBytes.Length > ushort.MaxValue - HeaderLength) {
                throw new ArgumentException("Junction target path is too long.", "targetPath");
            }

            byte[] reparseBuffer = new byte[substituteNameBytes.Length + HeaderLength];
            WriteUInt32(reparseBuffer, 0, IO_REPARSE_TAG_MOUNT_POINT);
            WriteUInt16(reparseBuffer, 4, checked((ushort)(substituteNameBytes.Length + 12)));
            WriteUInt16(reparseBuffer, 8, 0);
            WriteUInt16(reparseBuffer, 10, checked((ushort)substituteNameBytes.Length));
            WriteUInt16(reparseBuffer, 12, checked((ushort)(substituteNameBytes.Length + 2)));
            WriteUInt16(reparseBuffer, 14, 0);
            Buffer.BlockCopy(substituteNameBytes, 0, reparseBuffer, 16, substituteNameBytes.Length);

            using (SafeFileHandle handle = CreateFileW(
                linkPath,
                GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                IntPtr.Zero,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                IntPtr.Zero))
            {
                if (handle.IsInvalid) {
                    throw new Win32Exception(Marshal.GetLastWin32Error());
                }

                int bytesReturned;
                if (!DeviceIoControl(
                    handle,
                    FSCTL_SET_REPARSE_POINT,
                    reparseBuffer,
                    reparseBuffer.Length,
                    IntPtr.Zero,
                    0,
                    out bytesReturned,
                    IntPtr.Zero))
                {
                    throw new Win32Exception(Marshal.GetLastWin32Error());
                }
            }
        }

        private static void WriteUInt16(byte[] buffer, int offset, ushort value)
        {
            buffer[offset] = (byte)value;
            buffer[offset + 1] = (byte)(value >> 8);
        }

        private static void WriteUInt32(byte[] buffer, int offset, uint value)
        {
            buffer[offset] = (byte)value;
            buffer[offset + 1] = (byte)(value >> 8);
            buffer[offset + 2] = (byte)(value >> 16);
            buffer[offset + 3] = (byte)(value >> 24);
        }
    }
}
"@
}

function Set-JunctionTarget {
    param(
        [string]$LinkPath,
        [string]$TargetPath
    )

    Add-JunctionSupportType
    [CodexInstaller.Junction]::SetTarget($LinkPath, $TargetPath)
}

function Test-IsJunction {
    param(
        [string]$Path
    )

    if (-not (Test-Path -LiteralPath $Path)) {
        return $false
    }

    $item = Get-Item -LiteralPath $Path -Force
    return ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -and $item.LinkType -eq "Junction"
}

function Ensure-Junction {
    param(
        [string]$LinkPath,
        [string]$TargetPath,
        [string]$InstallerOwnedTargetPrefix
    )

    if (-not (Test-Path -LiteralPath $LinkPath)) {
        New-Item -ItemType Junction -Path $LinkPath -Target $TargetPath | Out-Null
        return
    }

    $item = Get-Item -LiteralPath $LinkPath -Force
    if (Test-IsJunction -Path $LinkPath) {
        $existingTarget = [string]$item.Target
        if (-not [string]::IsNullOrWhiteSpace($InstallerOwnedTargetPrefix)) {
            if (-not (Test-PathIsEqualOrDescendant -CandidatePath $existingTarget -RootPath $InstallerOwnedTargetPrefix)) {
                throw "Refusing to retarget junction at $LinkPath because it is not managed by this installer."
            }
        }
        if ($existingTarget.Equals($TargetPath, [System.StringComparison]::OrdinalIgnoreCase)) {
            return
        }

        # Keep the path itself in place and only retarget the junction. That
        # avoids a gap where current or the visible bin path disappears during
        # an update.
        Set-JunctionTarget -LinkPath $LinkPath -TargetPath $TargetPath
        return
    }

    if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
        throw "Refusing to replace non-junction reparse point at $LinkPath."
    }

    if ($item.PSIsContainer) {
        if ((Get-ChildItem -LiteralPath $LinkPath -Force | Select-Object -First 1) -ne $null) {
            throw "Refusing to replace non-empty directory at $LinkPath with a junction."
        }

        Remove-Item -LiteralPath $LinkPath -Force
        New-Item -ItemType Junction -Path $LinkPath -Target $TargetPath | Out-Null
        return
    }

    throw "Refusing to replace file at $LinkPath with a junction."
}

function Get-JunctionSnapshot {
    param(
        [string]$Path
    )

    if (-not (Test-Path -LiteralPath $Path)) {
        return [PSCustomObject]@{ Exists = $false; IsJunction = $false; Target = $null }
    }

    $item = Get-Item -LiteralPath $Path -Force
    $isJunction = Test-IsJunction -Path $Path
    return [PSCustomObject]@{
        Exists = $true
        IsJunction = $isJunction
        Target = if ($isJunction) { [string]$item.Target } else { $null }
    }
}

function Restore-JunctionSnapshot {
    param(
        [string]$Path,
        [PSCustomObject]$Snapshot
    )

    if ($Snapshot.IsJunction) {
        if (-not (Test-IsJunction -Path $Path)) {
            throw "Cannot restore the prior junction because the path was replaced: $Path"
        }
        Set-JunctionTarget -LinkPath $Path -TargetPath $Snapshot.Target
        return
    }

    if (Test-IsJunction -Path $Path) {
        Remove-Item -LiteralPath $Path -Force
    }
    if ($Snapshot.Exists -and -not (Test-Path -LiteralPath $Path)) {
        New-Item -ItemType Directory -Path $Path | Out-Null
    }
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

function Test-PackageContentsAreComplete {
    param(
        [string]$PackageDir,
        [string]$ExpectedVersion,
        [string]$ExpectedTarget
    )

    if (-not (Test-Path -LiteralPath $PackageDir -PathType Container)) {
        return $false
    }

    $requiredFiles = @(
        "bin\codex.exe",
        "bin\codex-code-mode-host.exe",
        "codex-path\rg.exe",
        "LICENSE",
        "NOTICE"
    )
    foreach ($name in $requiredFiles) {
        if (-not (Test-Path -LiteralPath (Join-Path $PackageDir $name) -PathType Leaf)) {
            return $false
        }
    }

    try {
        $metadata = Get-Content -LiteralPath (Join-Path $PackageDir "codex-package.json") -Raw | ConvertFrom-Json
    } catch {
        return $false
    }
    if ($metadata -isnot [pscustomobject]) { return $false }
    if (($metadata.layoutVersion -isnot [int] -and $metadata.layoutVersion -isnot [long]) -or
        $metadata.layoutVersion -notin @(2, 3)) { return $false }
    $aliasSuffix = if ($metadata.layoutVersion -eq 2) { "bat" } else { "exe" }
    $aliasPaths = @("codex-path/apply_patch.$aliasSuffix", "codex-path/applypatch.$aliasSuffix")
    foreach ($aliasPath in $aliasPaths) {
        if (-not (Test-Path -LiteralPath (Join-Path $PackageDir $aliasPath) -PathType Leaf)) {
            return $false
        }
    }
    $expectedMetadata = @{
        version = $ExpectedVersion
        target = $ExpectedTarget
        variant = "codex"
        entrypoint = "bin/codex.exe"
        resourcesDir = "codex-resources"
        pathDir = "codex-path"
    }
    foreach ($key in $expectedMetadata.Keys) {
        $property = $metadata.PSObject.Properties[$key]
        if ($null -eq $property -or $property.Value -cne $expectedMetadata[$key]) {
            return $false
        }
        if ($property.Value -isnot [string]) { return $false }
    }

    foreach ($key in @("bundleId", "files", "buildIdentity")) {
        if ($null -eq $metadata.PSObject.Properties[$key]) { return $false }
    }
    if ($metadata.bundleId -isnot [string] -or
        $metadata.bundleId -cnotmatch "^[0-9a-f]{64}$" -or
        $metadata.files -isnot [array] -or $metadata.files.Count -eq 0 -or
        $metadata.buildIdentity -isnot [pscustomobject]) {
        return $false
    }

    $declared = @{}
    $canonicalInventory = @()
    $aliasDigest = $null
    $aliasCount = 0
    $expectedMachine = switch ($ExpectedTarget) {
        "x86_64-pc-windows-msvc" { 0x8664 }
        "aarch64-pc-windows-msvc" { 0xAA64 }
        default { return $false }
    }
    foreach ($file in @($metadata.files)) {
        if ($file -isnot [pscustomobject]) { return $false }
        foreach ($propertyName in @("path", "role", "size", "sha256")) {
            if ($null -eq $file.PSObject.Properties[$propertyName]) {
                return $false
            }
        }
        if ($file.path -isnot [string] -or $file.role -isnot [string] -or
            [string]::IsNullOrWhiteSpace($file.role) -or $file.sha256 -isnot [string] -or
            $file.sha256 -cnotmatch "^[0-9a-f]{64}$" -or
            $file.size -isnot [ValueType] -or $file.size -is [bool] -or
            $file.size -is [double] -or $file.size -is [decimal]) { return $false }
        $size = 0L
        if (-not [long]::TryParse([string]$file.size, [ref]$size) -or $size -lt 0) { return $false }
        $relative = $file.path
        if ([string]::IsNullOrWhiteSpace($relative) -or $relative.StartsWith("/") -or
            $relative.StartsWith("\") -or $relative.Contains(":") -or
            $relative -match "(^|[\\/])\.\.?([\\/]|$)" -or
            $declared.ContainsKey($relative)) {
            return $false
        }
        $nativeRelative = $relative.Replace("/", [IO.Path]::DirectorySeparatorChar)
        $path = Join-Path $PackageDir $nativeRelative
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
            return $false
        }
        $item = Get-Item -LiteralPath $path
        $digest = Get-FileSha256 -Path $path
        if ($size -ne $item.Length -or $file.sha256 -cne $digest) {
            return $false
        }
        if ($relative.EndsWith(".exe", [StringComparison]::OrdinalIgnoreCase)) {
            $machine = Get-PeMachine -Path $path
            if ($null -eq $machine -or $machine -ne $expectedMachine) {
                return $false
            }
        }
        if ($metadata.layoutVersion -eq 3 -and $relative -cin $aliasPaths) {
            if ($file.role -cne "apply-patch-alias" -or $size -le 0 -or $size -gt 4MB -or
                ($null -ne $aliasDigest -and $aliasDigest -cne $digest)) { return $false }
            $aliasDigest = $digest
            $aliasCount += 1
        }
        $declared[$relative] = $true
        $canonicalInventory += [ordered]@{
            path = $relative
            role = [string]$file.role
            sha256 = [string]$file.sha256
            size = $size
        }
    }

    if ($metadata.layoutVersion -eq 3 -and
        ($aliasCount -ne $aliasPaths.Count -or
         $declared.ContainsKey("codex-path/apply_patch.bat") -or
         $declared.ContainsKey("codex-path/applypatch.bat"))) { return $false }
    $canonicalJson = ConvertTo-Json -InputObject @($canonicalInventory) -Compress -Depth 4
    $sha256 = [Security.Cryptography.SHA256]::Create()
    try {
        $bundleBytes = [Text.Encoding]::UTF8.GetBytes($canonicalJson)
        $expectedBundleId = ([BitConverter]::ToString($sha256.ComputeHash($bundleBytes))).Replace("-", "").ToLowerInvariant()
    } finally {
        $sha256.Dispose()
    }
    if ([string]$metadata.bundleId -cne $expectedBundleId) {
        return $false
    }

    $actual = @{}
    $packageRoot = [IO.Path]::GetFullPath($PackageDir).TrimEnd("\") + "\"
    foreach ($file in Get-ChildItem -LiteralPath $PackageDir -File -Recurse -Force) {
        $relative = $file.FullName.Substring($packageRoot.Length).Replace("\", "/")
        if ($relative -in @("codex-package.json", $InstallMetadataFile)) {
            continue
        }
        $actual[$relative] = $true
    }
    if ($actual.Count -ne $declared.Count) {
        return $false
    }
    foreach ($relative in $actual.Keys) {
        if (-not $declared.ContainsKey($relative)) {
            return $false
        }
    }

    return $true
}

function Remove-OldCompletedReleases {
    param(
        [string]$ReleasesDir,
        [string]$ActiveReleaseDir,
        [int]$RetainPrevious = 2
    )

    if (-not (Test-Path -LiteralPath $ReleasesDir -PathType Container)) {
        return
    }
    $active = [IO.Path]::GetFullPath($ActiveReleaseDir)
    $previous = @(Get-ChildItem -LiteralPath $ReleasesDir -Directory |
        Where-Object {
            -not $_.Name.StartsWith(".") -and
            $_.FullName -ine $active -and
            (Test-Path -LiteralPath (Join-Path $_.FullName $InstallMetadataFile) -PathType Leaf)
        } |
        Sort-Object LastWriteTimeUtc -Descending)
    foreach ($release in @($previous | Select-Object -Skip $RetainPrevious)) {
        Remove-Item -LiteralPath $release.FullName -Recurse -Force
    }
}

function Write-InstallMetadata {
    param(
        [string]$ReleaseDir,
        [string]$ResolvedVersion,
        [string]$Target,
        [string]$ArtifactIdentity,
        [object]$PackageMetadata,
        [object]$ChecksumMetadata
    )

    $metadataPath = Join-Path $ReleaseDir $InstallMetadataFile
    $tmpMetadataPath = "$metadataPath.$PID.$([Guid]::NewGuid().ToString('N')).tmp"
    try {
        @(
            'receiptVersion=2'
            "version=$ResolvedVersion"
            "target=$Target"
            "layout=Package"
            "repository=$ReleaseRepository"
            "releaseId=$($PackageMetadata.ReleaseId)"
            "assetId=$($PackageMetadata.AssetId)"
            "archiveSha256=$($PackageMetadata.Sha256)"
            "checksumAssetId=$($ChecksumMetadata.AssetId)"
            "checksumSha256=$($ChecksumMetadata.Sha256)"
            "artifactIdentity=$ArtifactIdentity"
        ) | Set-Content -LiteralPath $tmpMetadataPath -Encoding UTF8
        Move-Item -LiteralPath $tmpMetadataPath -Destination $metadataPath -Force
    }
    finally {
        if (Test-Path -LiteralPath $tmpMetadataPath -PathType Leaf) {
            Remove-Item -LiteralPath $tmpMetadataPath -Force
        }
    }
}

function Get-InstallMetadataField {
    param(
        [string]$ReleaseDir,
        [string]$Name
    )

    $metadataPath = Join-Path $ReleaseDir $InstallMetadataFile
    if (-not (Test-Path -LiteralPath $metadataPath -PathType Leaf)) {
        return $null
    }

    foreach ($line in Get-Content -LiteralPath $metadataPath) {
        if ($line.StartsWith("$Name=")) {
            return $line.Substring($Name.Length + 1)
        }
    }

    return $null
}

function Test-ReleaseIsComplete {
    param(
        [string]$ReleaseDir,
        [string]$ExpectedVersion,
        [string]$ExpectedTarget,
        [Parameter(Mandatory = $true)][string]$ArtifactIdentity,
        [Parameter(Mandatory = $true)][object]$PackageMetadata,
        [Parameter(Mandatory = $true)][object]$ChecksumMetadata
    )

    if (-not (Test-PackageContentsAreComplete -PackageDir $ReleaseDir -ExpectedVersion $ExpectedVersion -ExpectedTarget $ExpectedTarget)) {
        return $false
    }

    if ((Split-Path -Leaf $ReleaseDir) -ne "$ExpectedVersion-$ExpectedTarget-$ArtifactIdentity") {
        return $false
    }

    $metadataMatches = (Get-InstallMetadataField -ReleaseDir $ReleaseDir -Name "version") -eq $ExpectedVersion -and
        (Get-InstallMetadataField -ReleaseDir $ReleaseDir -Name "target") -eq $ExpectedTarget -and
        (Get-InstallMetadataField -ReleaseDir $ReleaseDir -Name "layout") -eq "Package" -and
        (Get-InstallMetadataField -ReleaseDir $ReleaseDir -Name "receiptVersion") -ceq '2' -and
        (Get-InstallMetadataField -ReleaseDir $ReleaseDir -Name "repository") -ceq $ReleaseRepository -and
        (Get-InstallMetadataField -ReleaseDir $ReleaseDir -Name "artifactIdentity") -ceq $ArtifactIdentity -and
        (Get-InstallMetadataField -ReleaseDir $ReleaseDir -Name "releaseId") -ceq $PackageMetadata.ReleaseId -and
        (Get-InstallMetadataField -ReleaseDir $ReleaseDir -Name "assetId") -ceq $PackageMetadata.AssetId -and
        (Get-InstallMetadataField -ReleaseDir $ReleaseDir -Name "archiveSha256") -ceq $PackageMetadata.Sha256 -and
        (Get-InstallMetadataField -ReleaseDir $ReleaseDir -Name "checksumAssetId") -ceq $ChecksumMetadata.AssetId -and
        (Get-InstallMetadataField -ReleaseDir $ReleaseDir -Name "checksumSha256") -ceq $ChecksumMetadata.Sha256
    if (-not $metadataMatches) {
        return $false
    }

    $codexPath = Join-Path $ReleaseDir "bin\codex.exe"
    return (Get-VersionFromBinary -CodexPath $codexPath) -ceq $ExpectedVersion
}

function Get-ExistingCodexCommand {
    $existing = Get-Command codex -ErrorAction SilentlyContinue
    if ($null -eq $existing) {
        return $null
    }

    return $existing.Source
}

function Get-ExistingCodexManager {
    param(
        [string]$ExistingPath,
        [string]$VisibleBinDir
    )

    if ([string]::IsNullOrWhiteSpace($ExistingPath)) {
        return $null
    }

    if (Test-PathIsEqualOrDescendant -CandidatePath $ExistingPath -RootPath $VisibleBinDir) {
        return $null
    }

    if ($ExistingPath -match "\\.bun\\") {
        return "bun"
    }

    if ($ExistingPath -match "node_modules" -or $ExistingPath -match "\\npm\\") {
        return "npm"
    }

    return $null
}

function Get-ConflictingInstall {
    param(
        [string]$VisibleBinDir
    )

    $existingPath = Get-ExistingCodexCommand
    if ([string]::IsNullOrWhiteSpace($existingPath) -or
        (Test-PathIsEqualOrDescendant -CandidatePath $existingPath -RootPath $VisibleBinDir)) {
        return $null
    }
    $manager = Get-ExistingCodexManager -ExistingPath $existingPath -VisibleBinDir $VisibleBinDir
    $managerLabel = if ($null -eq $manager) { "externally managed" } else { "$manager-managed" }
    Write-Step "Detected existing $managerLabel Codex at $existingPath"
    Write-WarningStep "Multiple managed Codex installs can be ambiguous because PATH order decides which one runs."

    return [PSCustomObject]@{
        Manager = $manager
        Path = $existingPath
    }
}

function Maybe-HandleConflictingInstall {
    param(
        [object]$Conflict
    )

    if ($null -eq $Conflict) {
        return
    }

    $manager = $Conflict.Manager

    if ($null -eq $manager) {
        Write-WarningStep "Leaving the externally managed Codex installed. The standalone install directory will be placed first on PATH."
        return
    }

    $uninstallArgs = if ($manager -eq "bun") {
        @("remove", "-g", "@openai/codex")
    } else {
        @("uninstall", "-g", "@openai/codex")
    }
    $uninstallCommand = if ($manager -eq "bun") { "bun" } else { "npm" }

    if (Prompt-YesNo "Uninstall the existing $manager-managed Codex now?") {
        Write-Step "Running: $uninstallCommand $($uninstallArgs -join ' ')"
        try {
            & $uninstallCommand @uninstallArgs
            if ($LASTEXITCODE -ne 0) {
                throw "$uninstallCommand exited with code $LASTEXITCODE."
            }
        } catch {
            Write-WarningStep "Failed to uninstall the existing $manager-managed Codex: $_ Continuing with the standalone install."
        }
    } else {
        Write-WarningStep "Leaving the existing $manager-managed Codex installed. PATH order will determine which codex runs."
    }
}

function Test-VisibleCodexCommand {
    param(
        [string]$VisibleBinDir
    )

    $codexCommand = Join-Path $VisibleBinDir "codex.exe"
    & $codexCommand --version *> $null
    if ($LASTEXITCODE -ne 0) {
        throw "Installed Codex command failed verification: $codexCommand --version"
    }
}

if ($env:OS -ne "Windows_NT") {
    Write-Error "install.ps1 supports Windows only."
    exit 1
}

if (-not [Environment]::Is64BitOperatingSystem) {
    Write-Error "Codex requires a 64-bit version of Windows."
    exit 1
}

$architecture = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture
$target = $null
$platformLabel = $null
switch ($architecture) {
    "Arm64" {
        $target = "aarch64-pc-windows-msvc"
        $platformLabel = "Windows (ARM64)"
    }
    "X64" {
        $target = "x86_64-pc-windows-msvc"
        $platformLabel = "Windows (x64)"
    }
    default {
        Write-Error "Unsupported architecture: $architecture"
        exit 1
    }
}

$codexHome = if ([string]::IsNullOrWhiteSpace($env:CODEX_HOME)) {
    Join-Path $env:USERPROFILE ".codex"
} else {
    $env:CODEX_HOME
}
$standaloneRoot = Join-Path $codexHome "packages\standalone"
$releasesDir = Join-Path $standaloneRoot "releases"
$currentDir = Join-Path $standaloneRoot "current"
$lockPath = Join-Path $standaloneRoot "install.lock"

$defaultVisibleBinDir = Join-Path $env:LOCALAPPDATA "Programs\OpenAI\Codex\bin"
if ([string]::IsNullOrWhiteSpace($env:CODEX_INSTALL_DIR)) {
    $visibleBinDir = $defaultVisibleBinDir
} else {
    $visibleBinDir = $env:CODEX_INSTALL_DIR
}

# Serialize activation, deletion and PATH updates under one persistent lock.
Invoke-WithInstallLock -LockPath $lockPath -Script {
if ($Uninstall) {
        if (Test-IsJunction -Path $visibleBinDir) {
            $visibleTarget = [string](Get-Item -LiteralPath $visibleBinDir -Force).Target
            if (-not (Test-PathIsEqualOrDescendant -CandidatePath $visibleTarget -RootPath $standaloneRoot)) {
                throw "Refusing to remove a visible bin junction not owned by this installer: $visibleBinDir"
            }
            Remove-Item -LiteralPath $visibleBinDir -Force
        } elseif (Test-Path -LiteralPath $visibleBinDir) {
            throw "Refusing to remove a non-junction visible bin path: $visibleBinDir"
        }
        foreach ($ownedPath in @($currentDir, $releasesDir)) {
            if (Test-Path -LiteralPath $ownedPath) {
                Remove-Item -LiteralPath $ownedPath -Recurse -Force
            }
        }
    # Keep install.lock and its parent: removing them after unlocking could
    # delete a successor install or let two writers lock different files.
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $newUserPath = Remove-PathEntry -PathValue $userPath -Entry $visibleBinDir
    if ($newUserPath -cne $userPath) {
        [Environment]::SetEnvironmentVariable("Path", $newUserPath, "User")
    }
    Write-Host "Codex CLI standalone installation removed successfully."
    exit 0
}

$currentVersion = Get-CurrentInstalledVersion -StandaloneCurrentDir $currentDir
$tarCommand = Get-NativeTarCommand
$releaseMetadata = $null
$resolvedVersion = Resolve-Version -ReleaseMetadata ([ref]$releaseMetadata)

if (-not [string]::IsNullOrWhiteSpace($currentVersion) -and $currentVersion -ne $resolvedVersion) {
    Write-Step "Updating Codex CLI from $currentVersion to $resolvedVersion"
} elseif (-not [string]::IsNullOrWhiteSpace($currentVersion)) {
    Write-Step "Updating Codex CLI"
} else {
    Write-Step "Installing Codex CLI"
}
Write-Step "Detected platform: $platformLabel"
Write-Step "Resolved version: $resolvedVersion"

$conflictingInstall = Get-ConflictingInstall -VisibleBinDir $visibleBinDir
$oldStandaloneBackup = $null

$packageAsset = "codex-package-$target.tar.gz"
$checksumAsset = "codex-package_SHA256SUMS"
if ($null -eq $releaseMetadata) {
    $releaseMetadata = Invoke-RestMethod -Uri (Get-ReleaseApiUri -RelativePath "tags/rust-v$resolvedVersion")
}
$packageMetadata = Find-ReleaseAssetMetadata -AssetName $packageAsset -ResolvedVersion $resolvedVersion -ReleaseMetadata $releaseMetadata
$checksumMetadata = Find-ReleaseAssetMetadata -AssetName $checksumAsset -ResolvedVersion $resolvedVersion -ReleaseMetadata $releaseMetadata
if ($null -eq $packageMetadata -or $null -eq $checksumMetadata) {
    throw "Could not find Codex standalone package release assets for Codex $resolvedVersion."
}
$artifactIdentity = Get-ReleaseArtifactIdentity -Repository $ReleaseRepository -PackageMetadata $packageMetadata -ChecksumMetadata $checksumMetadata
$releaseName = "$resolvedVersion-$target-$artifactIdentity"
$releaseDir = Join-Path $releasesDir $releaseName
$tempDir = Join-Path ([System.IO.Path]::GetTempPath()) ("codex-install-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $tempDir | Out-Null

try {
        Remove-StaleInstallArtifacts -ReleasesDir $releasesDir

        if (-not (Test-ReleaseIsComplete -ReleaseDir $releaseDir -ExpectedVersion $resolvedVersion -ExpectedTarget $target -ArtifactIdentity $artifactIdentity -PackageMetadata $packageMetadata -ChecksumMetadata $checksumMetadata)) {
            if (Test-Path -LiteralPath $releaseDir) {
                Write-WarningStep "Found incomplete existing release at $releaseDir. Reinstalling."
            }

            $archivePath = Join-Path $tempDir $packageAsset
            $checksumPath = Join-Path $tempDir $checksumAsset
            $stagingDir = Join-Path $releasesDir ".staging.$releaseName.$PID"

            Write-Step "Downloading Codex CLI"
            Invoke-WebRequest -Uri $checksumMetadata.Url -OutFile $checksumPath
            Test-ArchiveDigest -ArchivePath $checksumPath -ExpectedDigest $checksumMetadata.Sha256
            $expectedPackageDigest = Get-PackageArchiveDigest -ManifestPath $checksumPath -AssetName $packageAsset
            if ($expectedPackageDigest -cne $packageMetadata.Sha256) {
                throw 'Release archive digest disagrees with the selected checksum asset.'
            }
            Invoke-WebRequest -Uri $packageMetadata.Url -OutFile $archivePath
            Test-ArchiveDigest -ArchivePath $archivePath -ExpectedDigest $expectedPackageDigest

            New-Item -ItemType Directory -Force -Path $releasesDir | Out-Null
            if (Test-Path -LiteralPath $stagingDir) {
                Remove-Item -LiteralPath $stagingDir -Recurse -Force
            }
            New-Item -ItemType Directory -Force -Path $stagingDir | Out-Null
            & $tarCommand -xzf $archivePath -C $stagingDir
            if ($LASTEXITCODE -ne 0) {
                throw "Extracting the Codex package archive failed with exit code $LASTEXITCODE."
            }
            if (-not (Test-PackageContentsAreComplete -PackageDir $stagingDir -ExpectedVersion $resolvedVersion -ExpectedTarget $target)) {
                throw "Downloaded Codex package archive did not contain the expected package layout."
            }

            $stagedCodexPath = Join-Path $stagingDir "bin\codex.exe"
            $stagedVersion = Get-VersionFromBinary -CodexPath $stagedCodexPath
            if ($stagedVersion -cne $resolvedVersion) {
                throw "Downloaded Codex binary version did not match release metadata. Expected $resolvedVersion but got $stagedVersion."
            }

            Write-InstallMetadata -ReleaseDir $stagingDir -ResolvedVersion $resolvedVersion -Target $target -ArtifactIdentity $artifactIdentity -PackageMetadata $packageMetadata -ChecksumMetadata $checksumMetadata

            $repairBackup = $null
            if (Test-Path -LiteralPath $releaseDir) {
                $repairBackup = Join-Path $releasesDir ".repair-backup.$releaseName.$PID"
                if (Test-Path -LiteralPath $repairBackup) {
                    Remove-Item -LiteralPath $repairBackup -Recurse -Force
                }
                Move-Item -LiteralPath $releaseDir -Destination $repairBackup
            }
            try {
                Move-Item -LiteralPath $stagingDir -Destination $releaseDir
            } catch {
                if ($null -ne $repairBackup -and (Test-Path -LiteralPath $repairBackup) -and -not (Test-Path -LiteralPath $releaseDir)) {
                    Move-Item -LiteralPath $repairBackup -Destination $releaseDir
                }
                throw
            }
            if ($null -ne $repairBackup -and (Test-Path -LiteralPath $repairBackup)) {
                Remove-Item -LiteralPath $repairBackup -Recurse -Force
            }
        }

        $currentSnapshot = Get-JunctionSnapshot -Path $currentDir
        $visibleSnapshot = Get-JunctionSnapshot -Path $visibleBinDir
        $oldStandaloneBackup = $null
        try {
            New-Item -ItemType Directory -Force -Path $standaloneRoot | Out-Null
            Ensure-Junction -LinkPath $currentDir -TargetPath $releaseDir -InstallerOwnedTargetPrefix $releasesDir

            $visibleParent = Split-Path -Parent $visibleBinDir
            $currentBinDir = Join-Path $currentDir "bin"
            New-Item -ItemType Directory -Force -Path $visibleParent | Out-Null
            $oldStandaloneBackup = Move-OldStandaloneBinIfApproved -VisibleBinDir $visibleBinDir -DefaultVisibleBinDir $defaultVisibleBinDir
            Ensure-Junction -LinkPath $visibleBinDir -TargetPath $currentBinDir -InstallerOwnedTargetPrefix $standaloneRoot
            Test-VisibleCodexCommand -VisibleBinDir $visibleBinDir
        } catch {
            $activationError = $_
            if ($null -ne $oldStandaloneBackup -and (Test-Path -LiteralPath $oldStandaloneBackup)) {
                if (Test-Path -LiteralPath $visibleBinDir) {
                    Remove-Item -LiteralPath $visibleBinDir -Recurse -Force
                }
                Move-Item -LiteralPath $oldStandaloneBackup -Destination $visibleBinDir
            } else {
                Restore-JunctionSnapshot -Path $visibleBinDir -Snapshot $visibleSnapshot
            }
            Restore-JunctionSnapshot -Path $currentDir -Snapshot $currentSnapshot
            throw $activationError
        }
        # Activation is verified; cleanup failures must not prevent PATH setup.
        if ($null -ne $oldStandaloneBackup) {
            try {
                Remove-Item -LiteralPath $oldStandaloneBackup -Recurse -Force
            } catch {
                Write-Warning "Could not remove the old standalone backup at ${oldStandaloneBackup}: $_" -WarningAction Continue
            }
        }
        try {
            Remove-OldCompletedReleases -ReleasesDir $releasesDir -ActiveReleaseDir $releaseDir
        } catch {
            Write-Warning "Could not prune old completed Codex releases: $_" -WarningAction Continue
        }
} finally {
    Remove-Item -Recurse -Force $tempDir -ErrorAction SilentlyContinue
}

Maybe-HandleConflictingInstall -Conflict $conflictingInstall

$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
$prioritizeVisibleBin = $null -ne $conflictingInstall
if ($prioritizeVisibleBin) {
    $newUserPath = Prepend-PathEntry -PathValue $userPath -Entry $visibleBinDir
    if ($newUserPath -cne $userPath) {
        [Environment]::SetEnvironmentVariable("Path", $newUserPath, "User")
        Write-Step "PATH updated for future PowerShell sessions."
    } else {
        Write-Step "$visibleBinDir is already first on PATH."
    }
} elseif (-not (Path-Contains -PathValue $userPath -Entry $visibleBinDir)) {
    if ([string]::IsNullOrWhiteSpace($userPath)) {
        $newUserPath = $visibleBinDir
    } else {
        $newUserPath = "$visibleBinDir;$userPath"
    }

    [Environment]::SetEnvironmentVariable("Path", $newUserPath, "User")
    Write-Step "PATH updated for future PowerShell sessions."
} elseif (Path-Contains -PathValue $env:Path -Entry $visibleBinDir) {
    Write-Step "$visibleBinDir is already on PATH."
} else {
    Write-Step "PATH is already configured for future PowerShell sessions."
}

if ($prioritizeVisibleBin) {
    $env:Path = Prepend-PathEntry -PathValue $env:Path -Entry $visibleBinDir
} elseif (-not (Path-Contains -PathValue $env:Path -Entry $visibleBinDir)) {
    if ([string]::IsNullOrWhiteSpace($env:Path)) {
        $env:Path = $visibleBinDir
    } else {
        $env:Path = "$visibleBinDir;$env:Path"
    }
}

Write-Step "Current PowerShell session: codex"
Write-Step "Future PowerShell windows: open a new PowerShell window and run: codex"
Write-Host "Codex CLI $resolvedVersion installed successfully."
}

$codexCommand = Join-Path $visibleBinDir "codex.exe"
if (Prompt-YesNo "Start Codex now?") {
    Write-Step "Launching Codex"
    & $codexCommand
}
