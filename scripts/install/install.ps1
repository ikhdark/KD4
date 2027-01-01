<#
.SYNOPSIS
Install or remove the Windows standalone KD4 CLI.
.DESCRIPTION
Installation verifies release digests, stages the package under CODEX_HOME, and
exposes the selected binary on PATH. Release archives must use the current
package layout. Conflicts with npm, bun, or older standalone installs are
handled separately.
.PARAMETER Release
Semantic version at least 0.133.0 (not a prerelease of that floor) or latest. Defaults to CODEX_RELEASE, then latest.
.PARAMETER ReleaseRepository
GitHub owner/name for install/update. Defaults to CODEX_RELEASE_REPOSITORY, then ikhdark/KD4.
.PARAMETER Uninstall
Remove the owned installation and PATH entry. Retain the standalone root and
install.lock so concurrent installs continue to use the same lock.
.NOTES
CODEX_INSTALL_DIR overrides the visible directory. A relative value resolves from
the caller's current filesystem directory; use the same directory for uninstall.
#>
[CmdletBinding()]
param(
    [string]$Release = $env:CODEX_RELEASE,
    [string]$ReleaseRepository = $env:CODEX_RELEASE_REPOSITORY,
    [switch]$Uninstall,
    [Parameter(DontShow)]
    [switch]$ImportSharedHelpersOnly
)

# The Windows updater downloads this file alone. The local publisher imports
# only these definitions, before any installer configuration or side effects.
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

function ConvertTo-BundleInventoryEntry {
    param([string]$Path, [string]$Role, [string]$Sha256, [long]$Size)

    # Both callers have verified the lowercase hex digest against the file.
    return '{{"path":{0},"role":{1},"sha256":"{2}","size":{3}}}' -f
        (ConvertTo-BundleIdentityJsonString $Path), (ConvertTo-BundleIdentityJsonString $Role),
        $Sha256, $Size.ToString([Globalization.CultureInfo]::InvariantCulture)
}

function Get-BundleInventoryId {
    param([string[]]$CanonicalInventory)

    $canonicalJson = '[' + ($CanonicalInventory -join ',') + ']'
    $sha256 = [Security.Cryptography.SHA256]::Create()
    try {
        $bundleBytes = [Text.Encoding]::UTF8.GetBytes($canonicalJson)
        return ([BitConverter]::ToString($sha256.ComputeHash($bundleBytes))).Replace("-", "").ToLowerInvariant()
    } finally {
        $sha256.Dispose()
    }
}

function Get-CodexUserActivationMutexName {
    # Installer and publisher serialize User PATH changes across Windows sessions.
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    try {
        return 'Global\OpenAI.Codex.StandaloneInstaller.' + $identity.User.Value
    } finally {
        $identity.Dispose()
    }
}

function Resolve-AbsolutePath {
    param([string]$Path)

    if ([string]::IsNullOrWhiteSpace($Path)) {
        throw "Path cannot be empty."
    }
    $provider = $null
    $drive = $null
    $resolved = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Path, [ref]$provider, [ref]$drive)
    if ($provider.Name -ne "FileSystem") {
        throw "Expected a filesystem path: $Path"
    }
    return $resolved
}

function Add-BoundedProcessSupportType {
    if (([System.Management.Automation.PSTypeName]'CodexInstaller.BoundedProcess').Type) {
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
namespace CodexInstaller
{
    public static class BoundedProcess
    {
        public static int Run(string executable, string[] arguments, string workingDirectory, string output, bool includeStderr, int timeoutMilliseconds)
        {
            return CodexPublisher.BoundedProcess.RunInstaller(executable, arguments, workingDirectory, output, includeStderr, timeoutMilliseconds);
        }
    }
}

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
        private static void CheckJobStatus(bool ok, bool probe)
        {
            if (ok) return;
            var error = new Win32Exception(Marshal.GetLastWin32Error());
            if (probe)
                throw new UnconfirmedProbeCleanup("Could not confirm the Codex publisher probe job state: " + error.Message);
            throw new InvalidOperationException("Could not confirm the Codex installer subprocess job state.", error);
        }

        private static bool IsEmpty(SafeFileHandle job, bool probe)
        {
            BasicAccounting info;
            CheckJobStatus(QueryInformationJobObject(job, 1, out info, (uint)Marshal.SizeOf(typeof(BasicAccounting)), IntPtr.Zero), probe);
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

        internal static int RunInstaller(string executable, string[] arguments, string workingDirectory, string output, bool includeStderr, int timeoutMilliseconds)
        {
            var sa = new SecurityAttributes { Length = Marshal.SizeOf(typeof(SecurityAttributes)), InheritHandle = 1 };
            using (var job = CreateJobObjectW(IntPtr.Zero, IntPtr.Zero))
            {
                Check(!job.IsInvalid);
                using (var stdout = CreateFileW(output, 0x40000000, 1, ref sa, 2, 0x80, IntPtr.Zero))
                {
                    Check(!stdout.IsInvalid);
                    using (var nul = CreateFileW("NUL", 0xC0000000, 3, ref sa, 3, 0x80, IntPtr.Zero))
                    {
                        Check(!nul.IsInvalid);
                        return RunInJob(job, stdout, includeStderr ? stdout : nul, nul, executable, arguments, workingDirectory, null, timeoutMilliseconds);
                    }
                }
            }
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
            // A publisher probe inherits a separate stderr handle. The installer
            // deliberately redirects stderr to one of its two existing handles.
            bool probe = stderr != stdout && stderr != nul;
            int handleBytes = (probe ? 3 : 2) * IntPtr.Size;
            string role = probe ? "Codex publisher probe" : "Codex installer subprocess";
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
                handles = Marshal.AllocHGlobal(handleBytes);
                jobHandle = Marshal.AllocHGlobal(IntPtr.Size);
                Marshal.WriteIntPtr(handles, stdout.DangerousGetHandle());
                Marshal.WriteIntPtr(handles, IntPtr.Size, nul.DangerousGetHandle());
                if (probe) Marshal.WriteIntPtr(handles, 2 * IntPtr.Size, stderr.DangerousGetHandle());
                Marshal.WriteIntPtr(jobHandle, job.DangerousGetHandle());
                SetAttribute(attributes, HandleList, handles, handleBytes);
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
                Check(CreateProcessW(executable, command, IntPtr.Zero, IntPtr.Zero, true, ExtendedStartupInfo | NoWindow | (probe ? 0x400u : 0u), environment, workingDirectory, ref startup, out child));
                using (var process = new SafeFileHandle(child.Process, true))
                using (var thread = new SafeFileHandle(child.Thread, true))
                {
                    do
                    {
                        if (IsEmpty(job, probe))
                        {
                            uint code;
                            Check(GetExitCodeProcess(process, out code));
                            return unchecked((int)code);
                        }
                        Thread.Sleep(20);
                    } while (timer.ElapsedMilliseconds < timeoutMilliseconds);

                    CheckJobStatus(TerminateJobObject(job, 1), probe);
                    timer.Restart();
                    while (!IsEmpty(job, probe))
                    {
                        if (timer.ElapsedMilliseconds >= 5000)
                        {
                            string message = "Could not confirm termination of the " + role + " tree: " + executable;
                            if (probe) throw new UnconfirmedProbeCleanup(message);
                            throw new InvalidOperationException(message);
                        }
                        Thread.Sleep(20);
                    }
                    throw new TimeoutException(role + " exceeded " + timeoutMilliseconds + " ms: " + executable);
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

if ($ImportSharedHelpersOnly) { return }

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

$NonInteractive = $env:CODEX_NON_INTERACTIVE -match "^(?i:1|true|yes)$"
$InstallMetadataFile = "codex-install.env"
$MinimumSupportedVersion = "0.133.0"
# Match the --release-version contract in scripts/codex_package/cli.py.
$VersionNumberPattern = '0|[1-9][0-9]*'
$PrereleaseIdPattern = "$VersionNumberPattern|[0-9]*[A-Za-z-][0-9A-Za-z-]*"
$ReleaseVersionPattern = "\A(?:$VersionNumberPattern)\.(?:$VersionNumberPattern)\.(?:$VersionNumberPattern)(?:-(?:$PrereleaseIdPattern)(?:\.(?:$PrereleaseIdPattern))*)?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?\z"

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

    if ($Version -cne "latest" -and $Version -cnotmatch $ReleaseVersionPattern) {
        throw "Invalid Codex release version: $Version. Expected latest or x.y.z[-prerelease][+build]."
    }
}

function Assert-SupportedReleaseVersion {
    param(
        [string]$Version
    )

    $coreAndSuffix = $Version.Split([char[]]'-+', 2)
    $parts = $coreAndSuffix[0].Split('.')
    $minimumParts = $MinimumSupportedVersion.Split('.')
    $comparison = 0
    for ($i = 0; $i -lt $minimumParts.Length; $i++) {
        # SemVer components need not fit into System.Version's Int32 fields.
        $comparison = $parts[$i].Length.CompareTo($minimumParts[$i].Length)
        if ($comparison -eq 0) {
            $comparison = [string]::CompareOrdinal($parts[$i], $minimumParts[$i])
        }
        if ($comparison -ne 0) { break }
    }
    $isPrereleaseAtMinimum = $comparison -eq 0 -and $coreAndSuffix.Length -gt 1 -and $Version[$coreAndSuffix[0].Length] -eq '-'
    if ($comparison -lt 0 -or $isPrereleaseAtMinimum) {
        throw "Unsupported Codex release version: $Version. The standalone installer supports $MinimumSupportedVersion and newer."
    }
}

function Find-ReleaseAssetMetadata {
    param(
        [string]$AssetName,
        [object]$ReleaseMetadata
    )

    $release = $ReleaseMetadata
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

function Invoke-WithSharedActivationLock {
    param(
        [scriptblock]$Script,
        [int]$TimeoutSeconds = 120
    )

    # User PATH is shared across CODEX_HOME values, output directories and
    # Windows sessions. Retain the home lock; always acquire it first.
    $name = Get-CodexUserActivationMutexName
    $mutex = [Threading.Mutex]::new($false, $name)
    $acquired = $false
    try {
        try {
            $acquired = $mutex.WaitOne([TimeSpan]::FromSeconds($TimeoutSeconds))
        } catch [Threading.AbandonedMutexException] {
            # WaitOne granted the abandoned mutex. Inspect the actual state
            # under it rather than relying on the abandoned invocation.
            $acquired = $true
        }
        if (-not $acquired) {
            throw "Timed out after $TimeoutSeconds seconds waiting for the shared Codex activation lock."
        }
        & $Script
    } finally {
        if ($acquired) { $mutex.ReleaseMutex() }
        $mutex.Dispose()
    }
}

function Invoke-BoundedInstallerProcess {
    param(
        [string]$Executable,
        [string[]]$Arguments,
        [int]$TimeoutSeconds,
        [switch]$IncludeStderr
    )

    Add-BoundedProcessSupportType
    $workingDirectory = $ExecutionContext.SessionState.Path.CurrentFileSystemLocation.ProviderPath
    $executablePath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Executable)
    return [CodexInstaller.BoundedProcess]::Run($executablePath, $Arguments, $workingDirectory, $nativeOutputPath, $IncludeStderr.IsPresent, $TimeoutSeconds * 1000)
}

function Invoke-BoundedReleaseRequest {
    param(
        [string]$Uri,
        [string]$OutFile,
        [int]$TimeoutSeconds = 30
    )

    # Use the same PowerShell edition for HTTP behavior. The job deadline covers
    # the complete response, and a timed-out writer cannot retain the file.
    $shell = if ($PSVersionTable.PSEdition -eq 'Desktop') { 'powershell.exe' } else { 'pwsh.exe' }
    $responsePath = if ($OutFile) { $OutFile } else { Join-Path $tempDir "release.json" }
    $uri64 = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($Uri))
    $path64 = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($responsePath))
    $literalUri = "([Text.Encoding]::Unicode.GetString([Convert]::FromBase64String('$uri64')))"
    $literalPath = "([Text.Encoding]::Unicode.GetString([Convert]::FromBase64String('$path64')))"
    $request = if ($OutFile) {
        "Invoke-WebRequest -UseBasicParsing -Uri $literalUri -OutFile $literalPath"
    } else {
        "Invoke-RestMethod -UseBasicParsing -Uri $literalUri | ConvertTo-Json -Depth 100 -Compress | Set-Content -LiteralPath $literalPath -Encoding UTF8"
    }
    $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes(('$ErrorActionPreference = "Stop"; $ProgressPreference = "SilentlyContinue"; ' + $request)))
    $requestExit = Invoke-BoundedInstallerProcess -Executable (Join-Path $PSHOME $shell) -Arguments @('-NoProfile', '-NonInteractive', '-EncodedCommand', $encoded) -TimeoutSeconds $TimeoutSeconds -IncludeStderr
    if ($requestExit -ne 0) {
        $detail = Get-Content -LiteralPath $nativeOutputPath -Raw
        throw "Codex release request failed for ${Uri}: $detail"
    }
    if (-not $OutFile) {
        return Get-Content -LiteralPath $responsePath -Raw | ConvertFrom-Json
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
    param(
        [string]$RequestedVersion,
        [ref]$ReleaseMetadata
    )

    if ($RequestedVersion -cne "latest") {
        return $RequestedVersion
    }

    $release = Invoke-BoundedReleaseRequest -Uri (Get-ReleaseApiUri -RelativePath "latest")
    if ($null -eq $release.PSObject.Properties['tag_name'] -or -not $release.tag_name) {
        Write-Error "Failed to resolve the latest Codex release version."
        exit 1
    }

    $resolvedVersion = Normalize-Version -RawVersion $release.tag_name
    if ($resolvedVersion -ceq "latest") {
        throw "The latest Codex release did not specify a versioned tag."
    }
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

    # Ignore stderr warnings from a healthy binary. The same bounded probe is
    # used for installed, cached, staged, and newly visible executables.
    try {
        $versionExitCode = Invoke-BoundedInstallerProcess -Executable $CodexPath -Arguments @('--version') -TimeoutSeconds 15
    } catch {
        if ($_.Exception.InnerException -is [InvalidOperationException]) {
            # Do not treat unconfirmed subprocess cleanup as a cache miss.
            throw
        }
        Write-WarningStep "Could not probe the Codex version at ${CodexPath}: $_"
        return $null
    }
    if ($versionExitCode -ne 0) {
        return $null
    }

    $versionLine = Get-Content -LiteralPath $nativeOutputPath |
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

function Confirm-OldStandaloneReplacement {
    param(
        [string]$VisibleBinDir,
        [string]$DefaultVisibleBinDir
    )

    if (-not (Test-OldStandaloneBinLayout -VisibleBinDir $VisibleBinDir -DefaultVisibleBinDir $DefaultVisibleBinDir)) {
        return $null
    }

    $directoryIdentity = Get-InstallDirectoryIdentity -Path $VisibleBinDir
    Write-Step "We found an older Codex install at $VisibleBinDir"
    Write-WarningStep "To continue, Codex needs to update the install at this path."
    if (-not (Prompt-YesNo "Replace it with the current Codex setup now?")) {
        throw "Cannot replace older standalone install without confirmation: $VisibleBinDir"
    }
    return $directoryIdentity
}

function Move-OldStandaloneBinIfApproved {
    param(
        [string]$VisibleBinDir,
        [string]$DefaultVisibleBinDir,
        [string]$ApprovedDirectoryIdentity
    )

    if (-not (Test-OldStandaloneBinLayout -VisibleBinDir $VisibleBinDir -DefaultVisibleBinDir $DefaultVisibleBinDir)) {
        return $null
    }
    if (-not $ApprovedDirectoryIdentity -or (Get-InstallDirectoryIdentity -Path $VisibleBinDir) -cne $ApprovedDirectoryIdentity) {
        throw "The older standalone install at $VisibleBinDir changed. Run the installer again to review it."
    }

    $backupDir = "$VisibleBinDir.backup.$([DateTimeOffset]::UtcNow.ToUnixTimeSeconds()).$PID"
    Write-Step "Moving older standalone install to $backupDir"
    Move-Item -LiteralPath $VisibleBinDir -Destination $backupDir
    return $backupDir
}

function Add-JunctionSupportType {
    if (([System.Management.Automation.PSTypeName]'CodexInstaller.JunctionV3').Type) {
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
    public static class JunctionV3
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
        private const uint MOVEFILE_WRITE_THROUGH = 0x00000008;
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

        [StructLayout(LayoutKind.Sequential)]
        private struct FileInformation
        {
            public uint Attributes, CreatedLow, CreatedHigh, AccessedLow, AccessedHigh, WrittenLow, WrittenHigh;
            public uint VolumeSerial, SizeHigh, SizeLow, NumberOfLinks, IndexHigh, IndexLow;
        }

        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool GetFileInformationByHandle(SafeFileHandle handle, out FileInformation info);

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
        private static extern bool MoveFileExW(string source, string destination, uint flags);

        public static void MoveWithWriteThrough(string source, string destination)
        {
            // Never replace a destination or fall back to copying across volumes.
            if (!MoveFileExW(source, destination, MOVEFILE_WRITE_THROUGH))
                throw new Win32Exception(Marshal.GetLastWin32Error());
        }

        public static string GetIdentity(string path)
        {
            using (SafeFileHandle handle = CreateFileW(path, 0, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                IntPtr.Zero, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT, IntPtr.Zero))
            {
                if (handle.IsInvalid) throw new Win32Exception(Marshal.GetLastWin32Error());
                FileInformation info;
                if (!GetFileInformationByHandle(handle, out info)) throw new Win32Exception(Marshal.GetLastWin32Error());
                return info.VolumeSerial.ToString("X8") + ":" + info.IndexHigh.ToString("X8") + info.IndexLow.ToString("X8");
            }
        }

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

function Get-InstallDirectoryIdentity {
    param([string]$Path)

    Add-JunctionSupportType
    $fullPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Path)
    return [CodexInstaller.JunctionV3]::GetIdentity($fullPath)
}

function Get-PlainInstallDirectoryIdentity {
    param([string]$Path)

    try {
        $attributes = [IO.File]::GetAttributes($Path)
    } catch [IO.FileNotFoundException], [IO.DirectoryNotFoundException] {
        return $null
    }
    if (($attributes -band [IO.FileAttributes]::ReparsePoint) -or
        -not ($attributes -band [IO.FileAttributes]::Directory)) {
        throw "Refusing to use a file or reparse point as a Codex release directory: $Path"
    }
    return Get-InstallDirectoryIdentity -Path $Path
}

function Move-InstallArtifact {
    param([string]$Source, [string]$Destination)

    Add-JunctionSupportType
    [CodexInstaller.JunctionV3]::MoveWithWriteThrough($Source, $Destination)
}

function Set-JunctionTarget {
    param(
        [string]$LinkPath,
        [string]$TargetPath
    )

    Add-JunctionSupportType
    $fullLinkPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($LinkPath)
    [CodexInstaller.JunctionV3]::SetTarget($fullLinkPath, $TargetPath)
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
        [string]$InstallerOwnedTargetPrefix,
        [Parameter(Mandatory = $true)][PSCustomObject]$Snapshot
    )
    $publishedTarget = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($TargetPath)
    if (-not (Test-Path -LiteralPath $LinkPath)) {
        New-Item -ItemType Junction -Path $LinkPath -Target $publishedTarget | Out-Null
        $Snapshot.PublishedTarget = $publishedTarget
        $Snapshot.PublishedIdentity = Get-InstallDirectoryIdentity -Path $LinkPath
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
        if ($existingTarget.Equals($publishedTarget, [System.StringComparison]::OrdinalIgnoreCase)) {
            return
        }

        # Keep the path itself in place and only retarget the junction. That
        # avoids a gap where current or the visible bin path disappears during
        # an update.
        Set-JunctionTarget -LinkPath $LinkPath -TargetPath $publishedTarget
        $Snapshot.PublishedTarget = $publishedTarget
        $Snapshot.PublishedIdentity = Get-InstallDirectoryIdentity -Path $LinkPath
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
        $Snapshot.RemovedEmptyDirectory = $true
        New-Item -ItemType Junction -Path $LinkPath -Target $publishedTarget | Out-Null
        $Snapshot.PublishedTarget = $publishedTarget
        $Snapshot.PublishedIdentity = Get-InstallDirectoryIdentity -Path $LinkPath
        return
    }

    throw "Refusing to replace file at $LinkPath with a junction."
}

function Get-JunctionSnapshot {
    param(
        [string]$Path
    )

    if (-not (Test-Path -LiteralPath $Path)) {
        return [PSCustomObject]@{ IsJunction = $false; Target = $null; PublishedTarget = $null; PublishedIdentity = $null; RemovedEmptyDirectory = $false }
    }

    $item = Get-Item -LiteralPath $Path -Force
    $isJunction = Test-IsJunction -Path $Path
    return [PSCustomObject]@{
        PublishedTarget = $null
        PublishedIdentity = $null
        RemovedEmptyDirectory = $false
        IsJunction = $isJunction
        Target = if ($isJunction) { [string]$item.Target } else { $null }
    }
}

function Restore-JunctionSnapshot {
    param(
        [string]$Path,
        [PSCustomObject]$Snapshot
    )

    if ($null -ne $Snapshot.PublishedTarget) {
        # A failed Ensure-Junction is not evidence that we wrote the path.
        # Even after a successful write, do not undo a different target.
        $present = Get-JunctionSnapshot -Path $Path
        if (-not $present.IsJunction -or
            -not $present.Target.Equals($Snapshot.PublishedTarget, [System.StringComparison]::OrdinalIgnoreCase) -or
            -not $Snapshot.PublishedIdentity -or
            (Get-InstallDirectoryIdentity -Path $Path) -cne $Snapshot.PublishedIdentity) {
            throw "Refusing to roll back a junction that changed after activation: $Path"
        }
        if ($Snapshot.IsJunction) {
            Set-JunctionTarget -LinkPath $Path -TargetPath $Snapshot.Target
        } else {
            Remove-Item -LiteralPath $Path -Force
        }
    }
    if ($Snapshot.RemovedEmptyDirectory) {
        if (Test-Path -LiteralPath $Path) {
            throw "Refusing to restore an empty directory over an existing path: $Path"
        }
        New-Item -ItemType Directory -Path $Path | Out-Null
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
        $metadata = Get-Content -LiteralPath (Join-Path $PackageDir "codex-package.json") -Raw -Encoding UTF8 | ConvertFrom-Json
    } catch {
        return $false
    }
    if ($metadata -isnot [pscustomobject]) { return $false }
    $layoutProperty = $metadata.PSObject.Properties['layoutVersion']
    if ($null -eq $layoutProperty) { return $false }
    $layoutVersion = $layoutProperty.Value
    if (($layoutVersion -isnot [int] -and $layoutVersion -isnot [long]) -or
        $layoutVersion -ne 4) { return $false }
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
    $canonicalInventory = [Collections.Generic.List[string]]::new()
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
            ($relative -match "^codex-path[\\/]" -and $relative -cne "codex-path/rg.exe") -or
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
        $declared[$relative] = $true
        $canonicalEntry = ConvertTo-BundleInventoryEntry $relative $file.role $file.sha256 $size
        $canonicalInventory.Add($canonicalEntry)
    }

    $expectedBundleId = Get-BundleInventoryId $canonicalInventory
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

function Remove-ManagedRetiredRelease {
    param([string]$Path, [string]$Identity)

    $images = [Collections.Generic.List[IO.FileStream]]::new()
    $pending = [Collections.Generic.Stack[string]]::new()
    try {
        $pending.Push($Path)
        while ($pending.Count -gt 0) {
            foreach ($item in Get-ChildItem -LiteralPath ($pending.Pop()) -Force) {
                if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
                    throw "Ambiguous release contents at $($item.FullName)"
                }
                if ($item.PSIsContainer) {
                    $pending.Push($item.FullName)
                } elseif ($item.Extension -in @('.exe', '.dll')) {
                    # Windows denies write access to a mapped executable image.
                    # Keep all handles through executable-name removal, so
                    # a new launch cannot race the use check.
                    $images.Add([IO.File]::Open($item.FullName, [IO.FileMode]::Open,
                        [IO.FileAccess]::ReadWrite, [IO.FileShare]::Delete))
                }
            }
        }
        if ((Get-PlainInstallDirectoryIdentity -Path $Path) -cne $Identity) {
            throw "Release directory changed while checking for use: $Path"
        }
        # Check the entire generation before deleting anything. Remove the
        # executable names while the gate is held, then close the handles
        # before attempting recursive directory removal on Windows.
        foreach ($image in $images) { [IO.File]::Delete($image.Name) }
    } catch {
        Write-Warning "Keeping old Codex release at $($Path): $_" -WarningAction Continue
        return
    } finally {
        foreach ($image in $images) { $image.Dispose() }
    }

    Remove-Item -LiteralPath $Path -Recurse -Force
}

function Remove-RetiredInstallArtifacts {
    param([string]$ReleasesDir)

    if (-not (Test-Path -LiteralPath $ReleasesDir -PathType Container)) { return }
    foreach ($item in Get-ChildItem -LiteralPath $ReleasesDir -Directory -Force) {
        # Bind cleanup to the retired directory's identity after a crash.
        # Older repair backups have no identity proof; leave them alone.
        if ($item.Name -cnotmatch '\A\.repair-backup\.([0-9A-F]{8})-([0-9A-F]{16})\.[0-9a-f]{32}\z') { continue }
        $expected = $Matches[1] + ':' + $Matches[2]
        try {
            if ((Get-PlainInstallDirectoryIdentity -Path $item.FullName) -ceq $expected) {
                Remove-ManagedRetiredRelease -Path $item.FullName -Identity $expected
            }
        } catch {
            Write-Warning "Could not clean up old Codex release at $($item.FullName): $_" -WarningAction Continue
        }
    }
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
        $identity = Get-PlainInstallDirectoryIdentity -Path $release.FullName
        if ($null -ne $identity) {
            Remove-ManagedRetiredRelease -Path $release.FullName -Identity $identity
        }
    }
}

function Complete-ReleaseRepair {
    param([string]$ReleasesDir, [pscustomobject]$PreparedReceipt)

    $receiptPath = Join-Path $ReleasesDir '.repair-transaction.json'
    $resuming = $null -eq $PreparedReceipt
    if ($resuming) {
        if ($null -eq (Get-PlainInstallDirectoryIdentity -Path $ReleasesDir)) { return }
        try {
            $attributes = [IO.File]::GetAttributes($receiptPath)
        } catch [IO.FileNotFoundException] {
            return
        }
        if (($attributes -band ([IO.FileAttributes]::ReparsePoint -bor [IO.FileAttributes]::Directory)) -or
            ([IO.FileInfo]::new($receiptPath)).Length -gt 16KB) {
            throw "Refusing to recover an invalid Codex release repair receipt: $receiptPath"
        }
        $repair = Get-Content -LiteralPath $receiptPath -Raw -Encoding UTF8 | ConvertFrom-Json
    } else {
        $repair = $PreparedReceipt
    }

    # Never construct a path from unvalidated receipt components.
    if ($repair -isnot [pscustomobject]) { throw "Invalid Codex release repair receipt: $receiptPath" }
    foreach ($field in @('Version', 'Target', 'Artifact', 'StageName', 'Nonce', 'OldId', 'StagedId', 'PackageHash', 'InstallHash')) {
        $property = $repair.PSObject.Properties[$field]
        if ($null -eq $property -or $property.Value -isnot [string]) {
            throw "Invalid Codex release repair field $field at $receiptPath"
        }
    }
    $releaseName = "$($repair.Version)-$($repair.Target)-$($repair.Artifact)"
    if ($repair.Version -cnotmatch $ReleaseVersionPattern -or
        $repair.Target -cnotin @('x86_64-pc-windows-msvc', 'aarch64-pc-windows-msvc') -or
        $repair.Artifact -cnotmatch '\A[0-9a-f]{64}\z' -or $repair.Nonce -cnotmatch '\A[0-9a-f]{32}\z' -or
        $repair.StageName -cnotmatch ('\A\.staging\.' + [regex]::Escape($releaseName) + '\.[0-9]+\z') -or
        $repair.OldId -cnotmatch '\A[0-9A-F]{8}:[0-9A-F]{16}\z' -or
        $repair.StagedId -cnotmatch '\A[0-9A-F]{8}:[0-9A-F]{16}\z' -or $repair.StagedId -ceq $repair.OldId -or
        $repair.PackageHash -cnotmatch '\A[0-9a-f]{64}\z' -or $repair.InstallHash -cnotmatch '\A[0-9a-f]{64}\z') {
        throw "Invalid Codex release repair receipt: $receiptPath"
    }

    $release = Join-Path $ReleasesDir $releaseName
    $stage = Join-Path $ReleasesDir $repair.StageName
    $backup = Join-Path $ReleasesDir ".repair-backup.$($repair.OldId.Replace(':', '-')).$($repair.Nonce)"
    $releaseId = Get-PlainInstallDirectoryIdentity -Path $release
    $stageId = Get-PlainInstallDirectoryIdentity -Path $stage
    $backupId = Get-PlainInstallDirectoryIdentity -Path $backup
    $beforeSwap = $releaseId -ceq $repair.OldId -and $stageId -ceq $repair.StagedId -and $null -eq $backupId
    $interruptedSwap = $null -eq $releaseId -and $stageId -ceq $repair.StagedId -and $backupId -ceq $repair.OldId
    $published = $releaseId -ceq $repair.StagedId -and $null -eq $stageId -and $backupId -ceq $repair.OldId
    if ($resuming -and $null -eq $stageId) {
        # The staging write need not have survived a power loss. If no stage
        # remains, a proven old generation is safe to restore and retry.
        if ($null -eq $releaseId -and $backupId -ceq $repair.OldId) {
            Move-InstallArtifact -Source $backup -Destination $release
            Remove-Item -LiteralPath $receiptPath -Force
            return
        }
        if ($releaseId -ceq $repair.OldId -and $null -eq $backupId) {
            Remove-Item -LiteralPath $receiptPath -Force
            return
        }
    }
    if (-not ($beforeSwap -or $interruptedSwap -or $published)) {
        throw "Codex release repair has changed or ambiguous directories; preserving them and $receiptPath."
    }

    if ($resuming) {
        $candidate = if ($published) { $release } else { $stage }
        try {
            if ((Get-FileSha256 -Path (Join-Path $candidate 'codex-package.json')) -cne $repair.PackageHash -or
                (Get-FileSha256 -Path (Join-Path $candidate $InstallMetadataFile)) -cne $repair.InstallHash -or
                -not (Test-PackageContentsAreComplete -PackageDir $candidate -ExpectedVersion $repair.Version -ExpectedTarget $repair.Target)) {
                throw "Codex release repair candidate changed; preserving it and $receiptPath."
            }
        } catch {
            # If the replacement is damaged, restore the exact old directory
            # at the vacant release name, but retain the changed stage/receipt.
            $validationError = $_
            if ($interruptedSwap -and $null -eq (Get-PlainInstallDirectoryIdentity -Path $release) -and
                (Get-PlainInstallDirectoryIdentity -Path $backup) -ceq $repair.OldId) {
                Move-InstallArtifact -Source $backup -Destination $release
            }
            throw $validationError
        }
    }

    if ($beforeSwap) { Move-InstallArtifact -Source $release -Destination $backup }
    if (-not $published) {
        try {
            Move-InstallArtifact -Source $stage -Destination $release
        } catch {
            # Roll back ordinary promotion failures only when all names still
            # have the identities owned by this receipt. Keep it for restart.
            $promotionError = $_
            try {
                if ($null -eq (Get-PlainInstallDirectoryIdentity -Path $release) -and
                    (Get-PlainInstallDirectoryIdentity -Path $backup) -ceq $repair.OldId -and
                    (Get-PlainInstallDirectoryIdentity -Path $stage) -ceq $repair.StagedId) {
                    Move-InstallArtifact -Source $backup -Destination $release
                }
            } catch {
                Write-Warning "Could not restore the old Codex release; retained $($receiptPath) for recovery: $_" -WarningAction Continue
            }
            throw $promotionError
        }
    }
    Remove-Item -LiteralPath $receiptPath -Force
}

function Repair-InstalledRelease {
    param(
        [string]$ReleasesDir, [string]$ReleaseDir, [string]$StagingDir,
        [string]$Version, [string]$Target, [string]$Artifact
    )

    $stagedId = Get-PlainInstallDirectoryIdentity -Path $StagingDir
    if ($null -eq $stagedId) { throw "The validated Codex staging directory disappeared: $StagingDir" }
    $oldId = Get-PlainInstallDirectoryIdentity -Path $ReleaseDir
    if ($null -eq $oldId) {
        Move-InstallArtifact -Source $StagingDir -Destination $ReleaseDir
        return
    }
    if ($oldId -ceq $stagedId) { throw "Could not distinguish the old and staged Codex release directories." }
    $nonce = [guid]::NewGuid().ToString('N')
    $receipt = [pscustomobject]@{
        Version = $Version; Target = $Target; Artifact = $Artifact; Nonce = $nonce
        StageName = Split-Path -Leaf $StagingDir
        OldId = $oldId; StagedId = $stagedId
        PackageHash = Get-FileSha256 -Path (Join-Path $StagingDir 'codex-package.json')
        InstallHash = Get-FileSha256 -Path (Join-Path $StagingDir $InstallMetadataFile)
    }

    # Publish a flushed receipt before either directory move. Same-volume
    # write-through moves never replace an occupied destination.
    $tmpPath = Join-Path $ReleasesDir ".repair-receipt.$nonce.tmp"
    $receiptPath = Join-Path $ReleasesDir '.repair-transaction.json'
    $bytes = [Text.Encoding]::UTF8.GetBytes(($receipt | ConvertTo-Json -Compress))
    $stream = [IO.File]::Open($tmpPath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
    try {
        try {
            $stream.Write($bytes, 0, $bytes.Length)
            $stream.Flush($true)
        } finally {
            $stream.Dispose()
        }
        Move-InstallArtifact -Source $tmpPath -Destination $receiptPath
    } finally {
        if (Test-Path -LiteralPath $tmpPath -PathType Leaf) {
            Remove-Item -LiteralPath $tmpPath -Force
        }
    }
    Complete-ReleaseRepair -ReleasesDir $ReleasesDir -PreparedReceipt $receipt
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
            $application = Get-Command -Name $uninstallCommand -CommandType Application | Select-Object -First 1
            $executable = $application.Source
            if ([IO.Path]::GetExtension($executable) -in @('.cmd', '.bat')) {
                # npm commonly uses a batch shim. Launch it from a native
                # PowerShell child in the same job, not via cmd /c quoting.
                $quoted = @($executable) + $uninstallArgs | ForEach-Object { "'" + $_.Replace("'", "''") + "'" }
                $wrapper = '& ' + ($quoted -join ' ') + '; exit $LASTEXITCODE'
                $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($wrapper))
                $hostExecutable = if ($PSVersionTable.PSEdition -eq 'Core') { 'pwsh.exe' } else { 'powershell.exe' }
                $executable = Join-Path $PSHOME $hostExecutable
                $uninstallArgs = @('-NoLogo', '-NoProfile', '-NonInteractive', '-EncodedCommand', $encoded)
            }
            $exitCode = Invoke-BoundedInstallerProcess -Executable $executable -Arguments $uninstallArgs -TimeoutSeconds 120 -IncludeStderr
            Get-Content -LiteralPath $nativeOutputPath -Tail 20 | ForEach-Object { Write-Host $_ }
            if ($exitCode -ne 0) { throw "$uninstallCommand exited with code $exitCode." }
        } catch {
            Write-WarningStep "Optional $manager cleanup did not complete: $_ The standalone installation is already committed."
        }
    } else {
        Write-WarningStep "Leaving the existing $manager-managed Codex installed. PATH order will determine which codex runs."
    }
}

function Test-VisibleCodexCommand {
    param(
        [string]$VisibleBinDir,
        [string]$ExpectedVersion
    )

    $codexCommand = Join-Path $VisibleBinDir "codex.exe"
    if ((Get-VersionFromBinary -CodexPath $codexCommand) -cne $ExpectedVersion) {
        throw "Installed Codex command failed verification: $codexCommand --version (expected $ExpectedVersion)"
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
$codexHome = Resolve-AbsolutePath $codexHome
$standaloneRoot = Join-Path $codexHome "packages\standalone"
$releasesDir = Join-Path $standaloneRoot "releases"
$currentDir = Join-Path $standaloneRoot "current"
$lockPath = Join-Path $standaloneRoot "install.lock"

$defaultVisibleBinDir = if (-not [string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
    Resolve-AbsolutePath (Join-Path $env:LOCALAPPDATA "Programs\OpenAI\Codex\bin")
}
if ([string]::IsNullOrWhiteSpace($env:CODEX_INSTALL_DIR)) {
    if ($null -eq $defaultVisibleBinDir) { throw "LOCALAPPDATA is not set. Set CODEX_INSTALL_DIR explicitly." }
    $visibleBinDir = $defaultVisibleBinDir
} else {
    $visibleBinDir = Resolve-AbsolutePath $env:CODEX_INSTALL_DIR
}
if (-not $Uninstall -and $visibleBinDir.Contains(";")) {
    throw "CODEX_INSTALL_DIR cannot contain the PATH separator (;): $visibleBinDir"
}

if ($Uninstall) {
    Invoke-WithInstallLock -LockPath $lockPath -Script {
        Complete-ReleaseRepair -ReleasesDir $releasesDir
        Invoke-WithSharedActivationLock -Script {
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
        }
    }
    Write-Host "Codex CLI standalone installation removed successfully."
    exit 0
}

if ([string]::IsNullOrWhiteSpace($ReleaseRepository)) {
    $ReleaseRepository = "ikhdark/KD4"
}
$ReleaseRepository = $ReleaseRepository.Trim().ToLowerInvariant()
if ($ReleaseRepository -cnotmatch '\A[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?/(?!\.{1,2}\z)[A-Za-z0-9_.-]+\z') {
    throw "Invalid Codex release repository: $ReleaseRepository. Expected owner/name."
}
$ReleaseApiBase = "https://api.github.com/repos/$ReleaseRepository/releases"

$requestedVersion = Normalize-Version -RawVersion $Release
Assert-ValidReleaseVersion -Version $requestedVersion
if ($requestedVersion -cne "latest") {
    Assert-SupportedReleaseVersion -Version $requestedVersion
}

$installResult = [PSCustomObject]@{ Version = $null }
$tempDir = Join-Path ([System.IO.Path]::GetTempPath()) ("codex-install-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $tempDir | Out-Null
$nativeOutputPath = Join-Path $tempDir "native-output.log"
try {
    $conflictingInstall = Get-ConflictingInstall -VisibleBinDir $visibleBinDir
    # Confirm legacy migration without holding either installer lock. Check
    # the exact directory again under the shared lock before moving it.
    $approvedOldDirectory = Confirm-OldStandaloneReplacement -VisibleBinDir $visibleBinDir -DefaultVisibleBinDir $defaultVisibleBinDir
    Invoke-WithInstallLock -LockPath $lockPath -Script {
        # Resume a journaled repair before probing current, requesting release
        # metadata, or sweeping staging directories.
        Complete-ReleaseRepair -ReleasesDir $releasesDir
        $currentVersion = Get-CurrentInstalledVersion -StandaloneCurrentDir $currentDir
        $tarCommand = Get-NativeTarCommand
        $releaseMetadata = $null
        $resolvedVersion = Resolve-Version -RequestedVersion $requestedVersion -ReleaseMetadata ([ref]$releaseMetadata)
        $installResult.Version = $resolvedVersion
        $packageAsset = "codex-package-$target.tar.gz"
        $checksumAsset = "codex-package_SHA256SUMS"
        if ($null -eq $releaseMetadata) {
            $encodedTag = [Uri]::EscapeDataString("rust-v$resolvedVersion")
            $releaseMetadata = Invoke-BoundedReleaseRequest -Uri (Get-ReleaseApiUri -RelativePath "tags/$encodedTag")
        }
        $packageMetadata = Find-ReleaseAssetMetadata -AssetName $packageAsset -ReleaseMetadata $releaseMetadata
        $checksumMetadata = Find-ReleaseAssetMetadata -AssetName $checksumAsset -ReleaseMetadata $releaseMetadata
        if ($null -eq $packageMetadata -or $null -eq $checksumMetadata) {
            throw "Could not find Codex standalone package release assets for Codex $resolvedVersion."
        }
        $artifactIdentity = Get-ReleaseArtifactIdentity -Repository $ReleaseRepository -PackageMetadata $packageMetadata -ChecksumMetadata $checksumMetadata
        $releaseName = "$resolvedVersion-$target-$artifactIdentity"
        $releaseDir = Join-Path $releasesDir $releaseName

        if (-not [string]::IsNullOrWhiteSpace($currentVersion) -and $currentVersion -cne $resolvedVersion) {
            Write-Step "Updating Codex CLI from $currentVersion to $resolvedVersion"
        } elseif (-not [string]::IsNullOrWhiteSpace($currentVersion)) {
            Write-Step "Updating Codex CLI"
        } else {
            Write-Step "Installing Codex CLI"
        }
        Write-Step "Detected platform: $platformLabel"
        Write-Step "Resolved version: $resolvedVersion"

        # Keep latest selection, release caching, and staging serialized per
        # home, without holding the user-wide activation lock across requests.
        Remove-StaleInstallArtifacts -ReleasesDir $releasesDir

        if (-not (Test-ReleaseIsComplete -ReleaseDir $releaseDir -ExpectedVersion $resolvedVersion -ExpectedTarget $target -ArtifactIdentity $artifactIdentity -PackageMetadata $packageMetadata -ChecksumMetadata $checksumMetadata)) {
            if (Test-Path -LiteralPath $releaseDir) {
                Write-WarningStep "Found incomplete existing release at $releaseDir. Reinstalling."
            }

            $archivePath = Join-Path $tempDir $packageAsset
            $checksumPath = Join-Path $tempDir $checksumAsset
            $stagingDir = Join-Path $releasesDir ".staging.$releaseName.$PID"

            Write-Step "Downloading Codex CLI"
            Invoke-BoundedReleaseRequest -Uri $checksumMetadata.Url -OutFile $checksumPath
            Test-ArchiveDigest -ArchivePath $checksumPath -ExpectedDigest $checksumMetadata.Sha256
            $expectedPackageDigest = Get-PackageArchiveDigest -ManifestPath $checksumPath -AssetName $packageAsset
            if ($expectedPackageDigest -cne $packageMetadata.Sha256) {
                throw 'Release archive digest disagrees with the selected checksum asset.'
            }
            Invoke-BoundedReleaseRequest -Uri $packageMetadata.Url -OutFile $archivePath -TimeoutSeconds 300
            Test-ArchiveDigest -ArchivePath $archivePath -ExpectedDigest $expectedPackageDigest

            New-Item -ItemType Directory -Force -Path $releasesDir | Out-Null
            if (Test-Path -LiteralPath $stagingDir) {
                Remove-Item -LiteralPath $stagingDir -Recurse -Force
            }
            New-Item -ItemType Directory -Force -Path $stagingDir | Out-Null
            $tarExit = Invoke-BoundedInstallerProcess -Executable $tarCommand -Arguments @('-xzf', $archivePath, '-C', $stagingDir) -TimeoutSeconds 300 -IncludeStderr
            if ($tarExit -ne 0) {
                $detail = Get-Content -LiteralPath $nativeOutputPath -Raw
                throw "Extracting the Codex package archive failed with exit code ${tarExit}: $detail"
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

            Repair-InstalledRelease -ReleasesDir $releasesDir -ReleaseDir $releaseDir -StagingDir $stagingDir -Version $resolvedVersion -Target $target -Artifact $artifactIdentity
        }

        Invoke-WithSharedActivationLock -Script {
            $currentSnapshot = Get-JunctionSnapshot -Path $currentDir
            $visibleSnapshot = Get-JunctionSnapshot -Path $visibleBinDir
            $oldStandaloneBackup = $null
            try {
                New-Item -ItemType Directory -Force -Path $standaloneRoot | Out-Null
                Ensure-Junction -LinkPath $currentDir -TargetPath $releaseDir -InstallerOwnedTargetPrefix $releasesDir -Snapshot $currentSnapshot

                $visibleParent = Split-Path -Parent $visibleBinDir
                $currentBinDir = Join-Path $currentDir "bin"
                New-Item -ItemType Directory -Force -Path $visibleParent | Out-Null
                $oldStandaloneBackup = Move-OldStandaloneBinIfApproved -VisibleBinDir $visibleBinDir -DefaultVisibleBinDir $defaultVisibleBinDir -ApprovedDirectoryIdentity $approvedOldDirectory
                Ensure-Junction -LinkPath $visibleBinDir -TargetPath $currentBinDir -InstallerOwnedTargetPrefix $standaloneRoot -Snapshot $visibleSnapshot
                Test-VisibleCodexCommand -VisibleBinDir $visibleBinDir -ExpectedVersion $resolvedVersion
            } catch {
                $activationError = $_
                try {
                    Restore-JunctionSnapshot -Path $visibleBinDir -Snapshot $visibleSnapshot
                    if ($null -ne $oldStandaloneBackup -and (Test-Path -LiteralPath $oldStandaloneBackup)) {
                        if (Test-Path -LiteralPath $visibleBinDir) {
                            throw "Refusing to restore the older standalone install over an existing path: $visibleBinDir"
                        }
                        Move-Item -LiteralPath $oldStandaloneBackup -Destination $visibleBinDir
                    }
                } catch {
                    Write-Warning "Could not roll back the visible Codex path: $_" -WarningAction Continue
                }
                try {
                    Restore-JunctionSnapshot -Path $currentDir -Snapshot $currentSnapshot
                } catch {
                    Write-Warning "Could not roll back the current Codex path: $_" -WarningAction Continue
                }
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
                Remove-RetiredInstallArtifacts -ReleasesDir $releasesDir
                Remove-OldCompletedReleases -ReleasesDir $releasesDir -ActiveReleaseDir $releaseDir
            } catch {
                Write-Warning "Could not prune old completed Codex releases: $_" -WarningAction Continue
            }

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
        }
    }

    Write-Host "Codex CLI $($installResult.Version) installed successfully."
    # Optional external cleanup starts after commit and holds neither lock.
    Maybe-HandleConflictingInstall -Conflict $conflictingInstall
} finally {
    Remove-Item -LiteralPath $tempDir -Recurse -Force -ErrorAction SilentlyContinue
}

$prioritizeVisibleBin = $null -ne $conflictingInstall

if ($prioritizeVisibleBin) {
    $env:Path = Prepend-PathEntry -PathValue $env:Path -Entry $visibleBinDir
} elseif (-not (Path-Contains -PathValue $env:Path -Entry $visibleBinDir)) {
    if ([string]::IsNullOrWhiteSpace($env:Path)) {
        $env:Path = $visibleBinDir
    } else {
        $env:Path = "$visibleBinDir;$env:Path"
    }
}

Write-Step "Current PowerShell session: codex --help"
Write-Step "Future PowerShell windows: open a new PowerShell window and run: codex --help"
$codexCommand = Join-Path $visibleBinDir "codex.exe"
if (Prompt-YesNo "Show Codex help now?") {
    Write-Step "Showing Codex help"
    & $codexCommand --help
}
