<#
.SYNOPSIS
Prepare, train, optimize, or publish a profile-guided KD4 build.
.DESCRIPTION
Uses llvm-profdata from the pinned Rust toolchain. Prepare, Train, and Optimize
never install or restart Desktop. Compare the optimized bundle with a
same-source final build on held-out workloads before publishing. No speedup
is assumed.
.PARAMETER Stage
Prepare (default) builds a private instrumented bundle. Train records one
successful workload run. Optimize merges that run's profiles and builds without
installing. Publish revalidates the optimized bundle without rebuilding.
If source, settings, toolchain, or training artifacts drift, the runner
identifies which stage must be rerun.
.PARAMETER TrainingScript
Train requires a .ps1. Use the provided CODEX_CLI_PATH and
CODEX_CODE_MODE_HOST_PATH, not codex from PATH. The process also receives
CODEX_HOME, CODEX_SQLITE_HOME and a fresh LLVM_PROFILE_FILE. Run representative
workloads in a disposable workspace, check their outcomes, exit nonzero on
failure, and wait for all children to exit. Training may invoke the model.
Version or doctor probes alone are not representative.
.PARAMETER TrainingTimeoutSeconds
Wall-clock limit for the training process tree (default: 3600). The script
must report success and no descendants may still be running when it exits.
.PARAMETER BuildTimeoutSeconds
Wall-clock limit for each Prepare or Optimize build (default: 21600).
.PARAMETER WorkDir
Use the same state directory across stages (default: codex-rs/target/pgo).
Stages lock it exclusively. Raw profiles and prior training bundles are retained.
.PARAMETER LocalCodexHome
Select the fork home for training and activation. The default is the normal
fork home. The wrapper does not copy credentials or create a training corpus.
#>
# Profile-guided local publishing. Prepare/Train/Optimize never install or restart.
[CmdletBinding()]
param(
    [ValidateSet("Prepare", "Train", "Optimize", "Publish")]
    [string]$Stage = "Prepare",
    [string]$WorkDir,
    [string]$TrainingScript,
    [string]$RustyV8Archive,
    [switch]$AllowRustyV8Download,
    [string]$InstallDir = $env:CODEX_LOCAL_PUBLISH_DIR,
    [string]$LocalCodexHome = $env:CODEX_LOCAL_CODEX_HOME,
    [switch]$Force,
    [ValidateRange(1, 86400)]
    [int]$TrainingTimeoutSeconds = 3600,
    [ValidateRange(1, 86400)]
    [int]$BuildTimeoutSeconds = 21600
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
$script:PgoPublisher = Join-Path $PSScriptRoot "publish-local-codex.ps1"
$script:PgoRepoRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot "../.."))
$script:PgoArchive = $RustyV8Archive

function Invoke-PgoOwner {
    param([hashtable]$Options = @{}, [scriptblock]$Action)

    # Import into this function's scope: publisher parameters must not overwrite
    # the wrapper's Stage, paths, or switches, and its entrypoint must never run.
    . $script:PgoPublisher -ImportOnly -NoSccache -RepoRoot $script:PgoRepoRoot `
        -RustyV8Archive $script:PgoArchive @Options
    & $Action
}

function Get-PgoFileHash {
    param([string]$Path)
    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256 -ErrorAction Stop).Hash.ToLowerInvariant()
}

function Get-PgoSourceFingerprint {
    return Invoke-PgoOwnedProbe -Description "PGO source fingerprint" -Action {
        $snapshot = Get-LocalPublishBuildInputSnapshot -RepoRoot $RepoRoot
        if ($null -eq $snapshot) { throw "Could not fingerprint the PGO source/toolchain inputs." }
        $snapshot.Fingerprint
    }
}

function Assert-PgoSource {
    param([object]$State)
    if ($State.sourceFingerprint -cne (Get-PgoSourceFingerprint)) {
        throw "PGO source, toolchain, or build settings changed. Rerun Prepare and Train."
    }
}

function Get-PgoBuildProof {
    param([hashtable]$Options)
    return Invoke-PgoOwnedProbe -Options $Options -Description "PGO build proof" -Action {
        $paths = @(
            (Get-BuiltCodexPath -RepoRoot $RepoRoot -Profile $Profile),
            (Get-BuiltCodeModeHostPath -RepoRoot $RepoRoot -Profile $Profile),
            (Get-BuiltRipgrepPath -RepoRoot $RepoRoot -Profile $Profile)
        )
        $stampPath = Get-BuildStampPath -RepoRoot $RepoRoot -Profile $Profile
        $stamp = Read-BuildStamp -StampPath $stampPath
        $decision = Get-AutoSkipBuildDecision -RepoRoot $RepoRoot -StampPath $stampPath `
            -Profile $Profile -SourceExe $paths[0] -SourceCodeModeHostExe $paths[1]
        if (-not $decision.CanSkip) { throw "PGO build is not current: $($decision.Reason). Rerun its build stage." }
        if ($null -eq $stamp -or $stamp.SourceFingerprint -cne $decision.SourceSnapshot.Fingerprint) {
            throw "PGO build stamp changed while collecting proof. Rerun its build stage."
        }
        $names = @("codex.exe", "codex-code-mode-host.exe", "codex-rg.exe")
        $hashes = @($stamp.CodexSha256, $stamp.CodeModeHostSha256, $stamp.RipgrepSha256)
        $entries = for ($index = 0; $index -lt $paths.Count; $index++) {
            [pscustomobject]@{ relativePath = $names[$index]; sourcePath = $paths[$index]; sha256 = $hashes[$index] }
        }
        [pscustomobject]@{ fingerprint = $decision.SourceSnapshot.Fingerprint; entries = @($entries) }
    }
}

function Invoke-PgoNative {
    param(
        [string]$Program,
        [string[]]$CommandArgs,
        [string]$Description,
        [ValidateRange(1, 86400)]
        [int]$TimeoutSeconds = 900,
        [switch]$RequireExitedDescendants
    )

    # Match the publisher's literal argv transport and use the same Windows Job
    # owner. This adapter rejects a successful training parent that left children,
    # before the owner terminates them and confirms that the job is empty.
    $python = (Get-Command python -CommandType Application -ErrorAction Stop | Select-Object -First 1).Source
    $runner = @'
import json
import subprocess
import sys
import threading
from pathlib import Path

sys.path.insert(0, sys.argv[1])
from scripts.common.process_owner import (
    CleanupFailed, _cancel_after_exit, check_operation, operation, owned_process,
)

seconds, parent, require_exited_descendants = map(int, sys.argv[2:5])
argv = json.loads(Path(sys.argv[5]).read_text(encoding='utf-8'))
try:
    with operation(seconds) as scope:
        threading.Thread(target=_cancel_after_exit, args=(parent, scope), daemon=True).start()
        check_operation()
        with owned_process(argv, stdout=sys.stdout, stderr=sys.stderr) as process:
            while True:
                check_operation()
                try:
                    code = process.wait(timeout=0.1)
                    break
                except subprocess.TimeoutExpired:
                    pass
            check_operation()
            if code == 0 and require_exited_descendants:
                if process._codex_owned_job.build_resource_receipt()['activeProcesses']:
                    print('The training script exited before its descendants.', file=sys.stderr)
                    code = 1
except TimeoutError:
    print(f'PGO command exceeded its {seconds}-second deadline; process tree stopped.', file=sys.stderr)
    code = 124
except CleanupFailed as error:
    print(f'PGO could not confirm process-tree cleanup: {error}', file=sys.stderr)
    code = 1
sys.exit(code)
'@
    $argvPath = [IO.Path]::GetTempFileName()
    $previousPreference = $ErrorActionPreference
    try {
        $argvJson = ConvertTo-Json -InputObject (@($Program) + $CommandArgs) -Compress
        [IO.File]::WriteAllText($argvPath, $argvJson, [Text.UTF8Encoding]::new($false))
        $ErrorActionPreference = "Continue"
        & $python -I -B -c $runner $script:PgoRepoRoot $TimeoutSeconds $PID ([int]$RequireExitedDescendants.IsPresent) $argvPath
        $code = $LASTEXITCODE
    }
    finally {
        $ErrorActionPreference = $previousPreference
        [IO.File]::Delete($argvPath)
    }
    if ($code -ne 0) { throw "$Description failed with exit code $code." }
}

function Invoke-PgoOwnedProbe {
    param([hashtable]$Options = @{}, [scriptblock]$Action, [string]$Description)

    # Import the existing publisher functions in a fresh owned shell, so native
    # tools they start are covered too. Encode the result for Windows PowerShell
    # pipelines without losing non-ASCII paths to the console code page.
    $configJson = ConvertTo-Json -InputObject @{
        publisher = $script:PgoPublisher; repoRoot = $script:PgoRepoRoot
        archive = $script:PgoArchive; options = $Options
    } -Depth 4 -Compress
    $config = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($configJson))
    $probe = @"
Set-StrictMode -Version Latest
`$ErrorActionPreference = "Stop"
`$config = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('$config')) | ConvertFrom-Json
`$options = @{}
foreach (`$property in `$config.options.PSObject.Properties) { `$options[`$property.Name] = `$property.Value }
. `$config.publisher -ImportOnly -NoSccache -RepoRoot `$config.repoRoot -RustyV8Archive `$config.archive @options
`$result = & { $Action }
`$json = ConvertTo-Json -InputObject @{ value = `$result } -Depth 8 -Compress
[Console]::WriteLine([Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes(`$json)))
"@
    $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($probe))
    $output = @(Invoke-PgoNative -Program "powershell.exe" -CommandArgs @(
        "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-EncodedCommand", $encoded
    ) -Description $Description -TimeoutSeconds 900)
    if ($output.Count -ne 1) { throw "$Description did not return one result." }
    $json = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($output[0]))
    return (ConvertFrom-Json -InputObject $json).value
}

function Invoke-PgoPublisher {
    param([hashtable]$Options, [switch]$Publish)
    $arguments = @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", $script:PgoPublisher,
        "-Concise", "-NoSccache", "-RepoRoot", $script:PgoRepoRoot)
    foreach ($name in @($Options.Keys | Sort-Object)) { $arguments += @("-$name", [string]$Options[$name]) }
    if ($script:PgoArchive) { $arguments += @("-RustyV8Archive", $script:PgoArchive) }
    if ($AllowRustyV8Download) { $arguments += "-AllowRustyV8Download" }
    if ($Publish) {
        # Publish only the already verified optimized bundle; never silently
        # rebuild with old training data or bypass the existing live-turn checks.
        $arguments += @("-SkipBuild", "-ConfigureDesktopLocalCli", "-RestartDesktopIfNeeded",
            "-CloseRunningTargetTimeoutSeconds", "30", "-LocalCodexHome", $LocalCodexHome)
        if ($InstallDir) { $arguments += @("-InstallDir", $InstallDir) }
        if ($Force) { $arguments += "-Force" }
    }
    else {
        $arguments += @("-BuildOnly")
        Invoke-PgoNative -Program "powershell.exe" -CommandArgs $arguments -Description "PGO build" -TimeoutSeconds $BuildTimeoutSeconds
        return
    }

    # The live publisher owns activation and may start Desktop after committing.
    # Desktop deliberately outlives the publisher: enclosing this path in the
    # batch Job would terminate the newly restarted Desktop at successful exit.
    $previousPreference = $ErrorActionPreference
    try {
        $ErrorActionPreference = "Continue"
        & powershell.exe @arguments
        $code = $LASTEXITCODE
    }
    finally { $ErrorActionPreference = $previousPreference }
    if ($code -ne 0) { throw "PGO publisher failed with exit code $code." }
}

function Resolve-PgoProfdataTool {
    return Invoke-PgoOwnedProbe -Description "PGO toolchain resolution" -Action {
        Push-Location -LiteralPath (Join-Path $RepoRoot "codex-rs")
        try {
            $target = Get-LocalPublishBuildTarget -RepoRoot $RepoRoot -Profile "pgo"
            $probe = Invoke-LocalPublishRustProbe -Executable (Get-LocalPublishCompilerPath) -Arguments @('--print', 'sysroot')
            $sysroot = @($probe.Stdout.TrimEnd([char[]]"`r`n") -split '\r?\n')
            if ($probe.ExitCode -ne 0 -or $sysroot.Count -ne 1 -or [string]::IsNullOrWhiteSpace($sysroot[0])) {
                throw "Could not resolve the pinned Rust sysroot."
            }
        }
        finally { Pop-Location }
        $tool = Join-Path ([string]$sysroot[0]) "lib/rustlib/$target/bin/llvm-profdata.exe"
        if (-not (Test-Path -LiteralPath $tool -PathType Leaf)) {
            throw "Matching llvm-profdata is missing. From codex-rs run: rustup component add llvm-tools-preview"
        }
        $tool
    }
}

function Assert-PgoChildPath {
    param([string]$Parent, [string]$Path)
    $prefix = [IO.Path]::GetFullPath($Parent).TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
    if (-not [IO.Path]::GetFullPath($Path).StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)) {
        throw "PGO state references a path outside its owned directory: $Path"
    }
}

function Write-PgoState {
    param([object]$State, [string]$Path)
    $temporary = "$Path.$([Guid]::NewGuid().ToString('N')).tmp"
    try {
        [IO.File]::WriteAllText($temporary, ($State | ConvertTo-Json -Depth 8), [Text.UTF8Encoding]::new($false))
        if (Test-Path -LiteralPath $Path) {
            [IO.File]::Replace($temporary, $Path, [System.Management.Automation.Language.NullString]::Value)
        }
        else { [IO.File]::Move($temporary, $Path) }
    }
    finally { if (Test-Path -LiteralPath $temporary) { Remove-Item -LiteralPath $temporary } }
}

function Read-PgoState {
    param([string]$Path, [string]$Root)
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { throw "PGO state is missing. Run Prepare first." }
    $state = [IO.File]::ReadAllText($Path) | ConvertFrom-Json -ErrorAction Stop
    if ($state.schemaVersion -ne 1 -or -not [string]::Equals($state.repoRoot, $script:PgoRepoRoot, [StringComparison]::OrdinalIgnoreCase)) {
        throw "PGO state belongs to another checkout or schema. Use a new WorkDir."
    }
    Assert-PgoChildPath -Parent (Join-Path $Root "runs") -Path $state.runDirectory
    Assert-PgoChildPath -Parent $state.runDirectory -Path $state.bundleDirectory
    if ($state.rawDirectory) { Assert-PgoChildPath -Parent $state.runDirectory -Path $state.rawDirectory }
    if ($state.profileData) { Assert-PgoChildPath -Parent $state.runDirectory -Path $state.profileData }
    return $state
}

function Assert-PgoTrainingBundle {
    param([object]$State)
    $expected = @("codex.exe", "codex-code-mode-host.exe", "codex-rg.exe")
    if (-not $State.prepared -or @($State.entries).Count -ne $expected.Count) { throw "PGO preparation is incomplete. Rerun Prepare." }
    foreach ($name in $expected) {
        $entry = @($State.entries | Where-Object { $_.relativePath -ceq $name })
        if ($entry.Count -ne 1 -or $entry[0].sha256 -cne (Get-PgoFileHash (Join-Path $State.bundleDirectory $name))) {
            throw "Instrumented training bundle changed. Rerun Prepare."
        }
    }
}

function Assert-PgoTrainingStopped {
    param([object]$State)
    Invoke-PgoOwner -Action {
        $script:RunningTargetProcessProbeError = $null
        $script:RunningTargetProcessProbeWarnings = [Collections.Generic.List[string]]::new()
        foreach ($entry in $State.entries) {
            if (@(Get-RunningCodexTargetProcesses -TargetPath (Join-Path $State.bundleDirectory $entry.relativePath)).Count -gt 0) {
                throw "An instrumented training process is still running. Wait for all training children to exit."
            }
        }
        if ($script:RunningTargetProcessProbeError -or $script:RunningTargetProcessProbeWarnings.Count -gt 0) {
            throw "Could not verify that instrumented training processes have exited."
        }
    }
}

function Get-PgoRawSnapshot {
    param([string]$Directory)
    $files = @(Get-ChildItem -LiteralPath $Directory -Recurse -File -Filter "*.profraw" | Sort-Object FullName)
    if ($files.Count -eq 0) { throw "Training produced no .profraw files. Ensure it runs the instrumented fork and exits cleanly." }
    $records = foreach ($file in $files) {
        if ($file.Length -eq 0) { throw "Training produced an empty profile: $($file.FullName)" }
        "$($file.FullName):$($file.Length):$(Get-PgoFileHash $file.FullName)"
    }
    $fingerprint = Invoke-PgoOwner -Action { Get-TextSha256 -Value ($records -join "`n") }
    return [pscustomobject]@{ files = $files; fingerprint = $fingerprint }
}

if ($TrainingScript -and $Stage -ne "Train") { throw "-TrainingScript is only valid for Train." }
if ($Force -and $Stage -ne "Publish") { throw "-Force is only valid for Publish." }
if ($Stage -eq "Train") {
    if ([string]::IsNullOrWhiteSpace($TrainingScript) -or -not (Test-Path -LiteralPath $TrainingScript -PathType Leaf)) {
        throw "Train requires an existing -TrainingScript (.ps1) containing representative workloads."
    }
    $TrainingScript = (Resolve-Path -LiteralPath $TrainingScript).ProviderPath
    if ([IO.Path]::GetExtension($TrainingScript) -ine ".ps1") { throw "TrainingScript must be a PowerShell .ps1 file." }
}
if (-not $WorkDir) { $WorkDir = Join-Path $script:PgoRepoRoot "codex-rs/target/pgo" }
$paths = Invoke-PgoOwner -Options @{ LocalCodexHome = $LocalCodexHome } -Action {
    [pscustomobject]@{
        WorkDir = Resolve-AbsolutePath $WorkDir
        LocalCodexHome = if ([string]::IsNullOrWhiteSpace($LocalCodexHome)) { Get-DefaultLocalCodexHome } else { Resolve-AbsolutePath $LocalCodexHome }
    }
}
$WorkDir = $paths.WorkDir
$repoPrefix = $script:PgoRepoRoot.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
if ($WorkDir -ieq $script:PgoRepoRoot -or $WorkDir.StartsWith($repoPrefix, [StringComparison]::OrdinalIgnoreCase)) {
    Assert-PgoChildPath -Parent (Join-Path $script:PgoRepoRoot "codex-rs/target") -Path $WorkDir
}
$LocalCodexHome = $paths.LocalCodexHome
# Refuse flag overrides before doing expensive builds or making state directories.
foreach ($item in Get-ChildItem Env:) {
    if ($item.Name -like "CARGO_PROFILE_*" -or $item.Name -in @("CARGO_INCREMENTAL", "RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS")) {
        throw "Unset $($item.Name) before running the PGO workflow."
    }
}
$tool = Resolve-PgoProfdataTool
[void][IO.Directory]::CreateDirectory($WorkDir)
$lock = $null
try {
    try { $lock = [IO.File]::Open((Join-Path $WorkDir "workflow.lock"), [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None) }
    catch { throw "Another PGO stage owns this WorkDir, or its lock is unavailable: $WorkDir" }
    $statePath = Join-Path $WorkDir "state.json"
    if ($Stage -eq "Prepare") {
        if (Test-Path -LiteralPath $statePath) { [void](Read-PgoState -Path $statePath -Root $WorkDir) }
        elseif (@(Get-ChildItem -LiteralPath $WorkDir -Force | Where-Object { $_.Name -ne "workflow.lock" }).Count -gt 0) {
            throw "WorkDir contains unowned files. Choose a new empty WorkDir. Nothing was removed."
        }
        $run = Join-Path $WorkDir "runs/$([Guid]::NewGuid().ToString('N'))"
        $generation = Join-Path $run "raw"
        $bundle = Join-Path $run "bundle"
        [void][IO.Directory]::CreateDirectory($generation)
        [void][IO.Directory]::CreateDirectory($bundle)
        $state = [pscustomobject][ordered]@{
            schemaVersion = 1; repoRoot = $script:PgoRepoRoot; sourceFingerprint = Get-PgoSourceFingerprint
            runDirectory = $run; bundleDirectory = $bundle; prepared = $false; entries = @()
            trained = $false; rawDirectory = $null; trainingScriptSha256 = $null; trainingProfilesFingerprint = $null
            profileData = $null; profileDataSha256 = $null; optimizedBuild = $null
        }
        Write-PgoState -State $state -Path $statePath
        $options = @{ Profile = "pgo"; PgoGenerateDirectory = $generation }
        Invoke-PgoPublisher -Options $options
        $proof = Get-PgoBuildProof -Options $options
        foreach ($entry in $proof.entries) {
            $destination = Join-Path $bundle $entry.relativePath
            [void][IO.Directory]::CreateDirectory((Split-Path -Parent $destination))
            Copy-Item -LiteralPath $entry.sourcePath -Destination $destination
            if ($entry.sha256 -cne (Get-PgoFileHash $destination)) { throw "Training bundle changed while copying. Rerun Prepare." }
        }
        Assert-PgoSource $state
        $state.entries = @($proof.entries)
        $state.prepared = $true
        Write-PgoState -State $state -Path $statePath
        Write-Output "PGO instrumented bundle ready. Next: just publish-local-codex-pgo -Stage Train -WorkDir `"$WorkDir`" -TrainingScript <workloads.ps1>"
        return
    }

    $state = Read-PgoState -Path $statePath -Root $WorkDir
    Assert-PgoSource $state
    Assert-PgoTrainingBundle $state
    Assert-PgoTrainingStopped $state
    if ($Stage -eq "Train") {
        $trainingSqliteHome = Invoke-PgoOwner -Options @{ LocalCodexHome = $LocalCodexHome } -Action {
            Get-DefaultLocalCodexSqliteHome -LocalCodexHome $LocalCodexHome
        }
        $state.trained = $false
        $state.profileData = $null
        $state.profileDataSha256 = $null
        $state.optimizedBuild = $null
        $state.rawDirectory = Join-Path $state.runDirectory "raw/$([Guid]::NewGuid().ToString('N'))"
        [void][IO.Directory]::CreateDirectory($state.rawDirectory)
        $state.trainingScriptSha256 = Get-PgoFileHash $TrainingScript
        Write-PgoState -State $state -Path $statePath
        $environment = @{
            LLVM_PROFILE_FILE = Join-Path $state.rawDirectory "%m-%p.profraw"
            CODEX_CLI_PATH = Join-Path $state.bundleDirectory "codex.exe"
            CODEX_CODE_MODE_HOST_PATH = Join-Path $state.bundleDirectory "codex-code-mode-host.exe"
            CODEX_HOME = $LocalCodexHome
            CODEX_SQLITE_HOME = $trainingSqliteHome
        }
        $previous = @{}
        try {
            foreach ($name in $environment.Keys) {
                $previous[$name] = [Environment]::GetEnvironmentVariable($name, "Process")
                [Environment]::SetEnvironmentVariable($name, $environment[$name], "Process")
            }
            Invoke-PgoNative -Program "powershell.exe" -CommandArgs @("-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", $TrainingScript) `
                -Description "PGO training script" -TimeoutSeconds $TrainingTimeoutSeconds -RequireExitedDescendants
        }
        finally { foreach ($name in $previous.Keys) { [Environment]::SetEnvironmentVariable($name, $previous[$name], "Process") } }
        Assert-PgoTrainingStopped $state
        Assert-PgoSource $state
        Assert-PgoTrainingBundle $state
        if ($state.trainingScriptSha256 -cne (Get-PgoFileHash $TrainingScript)) { throw "TrainingScript changed during training. Rerun Train." }
        $state.trainingProfilesFingerprint = (Get-PgoRawSnapshot $state.rawDirectory).fingerprint
        $state.trained = $true
        Write-PgoState -State $state -Path $statePath
        Write-Output "PGO training complete. Next: just publish-local-codex-pgo -Stage Optimize -WorkDir `"$WorkDir`""
        return
    }
    if (-not $state.trained) { throw "No successful training run is recorded. Run Train first." }
    $raw = Get-PgoRawSnapshot $state.rawDirectory
    if ($raw.fingerprint -cne $state.trainingProfilesFingerprint) { throw "Training profiles changed after training completed. Rerun Train." }
    if ($Stage -eq "Optimize") {
        $state.profileData = $null
        $state.profileDataSha256 = $null
        $state.optimizedBuild = $null
        Write-PgoState -State $state -Path $statePath
        $inputList = Join-Path $state.runDirectory "merge-inputs.txt"
        # llvm-profdata's input list avoids the Windows native argument-length limit.
        $lines = @($raw.files | ForEach-Object { "1,$($_.FullName)" })
        [IO.File]::WriteAllLines($inputList, [string[]]$lines, [Text.UTF8Encoding]::new($false))
        $temporaryProfile = Join-Path $state.runDirectory "merged-$([Guid]::NewGuid().ToString('N')).profdata"
        Invoke-PgoNative -Program $tool -CommandArgs @("merge", "--sparse", "--failure-mode=any", "--input-files=$inputList", "-o", $temporaryProfile) `
            -Description "PGO profile merge" -TimeoutSeconds 1800
        Assert-PgoTrainingStopped $state
        Assert-PgoSource $state
        if ((Get-PgoRawSnapshot $state.rawDirectory).fingerprint -cne $raw.fingerprint) { throw "Training profiles changed during merge. Rerun Train." }
        $hash = Get-PgoFileHash $temporaryProfile
        $profilePath = Join-Path $state.runDirectory "profile-$hash.profdata"
        if (Test-Path -LiteralPath $profilePath) {
            if ((Get-PgoFileHash $profilePath) -cne $hash) { throw "An existing content-addressed profile was modified. Use a new WorkDir." }
            Remove-Item -LiteralPath $temporaryProfile
        }
        else { [IO.File]::Move($temporaryProfile, $profilePath) }
        $options = @{ Profile = "pgo"; PgoProfileData = $profilePath }
        Invoke-PgoPublisher -Options $options
        $state.optimizedBuild = Get-PgoBuildProof -Options $options
        Assert-PgoSource $state
        $state.profileData = $profilePath
        $state.profileDataSha256 = $hash
        Write-PgoState -State $state -Path $statePath
        Write-Output "PGO optimized bundle ready; no speedup is assumed. Compare held-out workloads before publishing."
        Write-Output "Next, outside Codex when chats are idle: just publish-local-codex-pgo -Stage Publish -WorkDir `"$WorkDir`""
        return
    }
    if (-not $state.profileData -or $null -eq $state.optimizedBuild -or (Get-PgoFileHash $state.profileData) -cne $state.profileDataSha256) {
        throw "The optimized PGO build/profile is missing or changed. Run Optimize first."
    }
    $options = @{ Profile = "pgo"; PgoProfileData = $state.profileData }
    $proof = Get-PgoBuildProof -Options $options
    if ($proof.fingerprint -cne $state.optimizedBuild.fingerprint) { throw "Optimized build identity changed. Rerun Optimize." }
    foreach ($entry in $proof.entries) {
        $recorded = @($state.optimizedBuild.entries | Where-Object { $_.relativePath -ceq $entry.relativePath })
        if ($recorded.Count -ne 1 -or $recorded[0].sha256 -cne $entry.sha256) {
            throw "Optimized bundle bytes changed after Optimize. Rerun Optimize."
        }
    }
    Invoke-PgoPublisher -Options $options -Publish
}
finally { if ($null -ne $lock) { $lock.Dispose() } }
