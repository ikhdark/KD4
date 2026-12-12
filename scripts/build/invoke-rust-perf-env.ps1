#Requires -Version 7.5
param(
    [Alias("NoSccache")]
    [switch]$NoCompilerWrappers,
    [string]$WorkingDirectory,
    [string]$CargoTargetLane,
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$ProgramArgs
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

. (Join-Path $PSScriptRoot "common-rust-env.ps1")

function ConvertTo-SafeCargoLaneName {
    param(
        [string]$Value
    )

    $safe = ([string]$Value -replace "[^A-Za-z0-9_.-]", "-").Trim("-")
    if ([string]::IsNullOrWhiteSpace($safe) -or $safe -match "^\.+$") {
        throw "Cargo target lane cannot be empty."
    }
    return $safe
}

function Restore-ProcessEnvironmentVariable {
    param(
        [string]$Name,
        [AllowNull()]
        [string]$Value,
        [bool]$WasSet
    )

    if ($WasSet) {
        [System.Environment]::SetEnvironmentVariable(
            $Name,
            $Value,
            [System.EnvironmentVariableTarget]::Process
        )
    }
    else {
        Remove-Item "Env:$Name" -ErrorAction SilentlyContinue
    }
}

function Format-EnvProofValue {
    param(
        [string]$Name
    )

    $value = [System.Environment]::GetEnvironmentVariable($Name, "Process")
    if ($null -eq $value) {
        return "<unset>"
    }
    if ($value -eq "") {
        return "<empty>"
    }
    return $value
}

function Test-ProgramArgsHaveCargoTargetDir {
    param(
        [string[]]$CommandArgs
    )

    $subcommandIndex = Get-CargoSubcommandIndex -CommandArgs $CommandArgs
    if ($subcommandIndex -lt 0) {
        return $false
    }

    $startIndex = $subcommandIndex + 1
    if ($CommandArgs[$subcommandIndex] -eq "nextest") {
        $nextestCommandIndex = $subcommandIndex + 1
        if (
            $nextestCommandIndex -lt $CommandArgs.Count -and
            $CommandArgs[$nextestCommandIndex] -in @("archive", "run")
        ) {
            $startIndex = $nextestCommandIndex + 1
        }
    }

    return Test-CargoTargetDirArgumentPresent -CommandArgs $CommandArgs -StartIndex $startIndex
}

$repoRoot = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot "../.."))
if ($null -eq $ProgramArgs -or $ProgramArgs.Count -eq 0) {
    throw "No command was provided."
}

$oldSccacheBaseDir = $env:SCCACHE_BASEDIRS
$oldSccacheCacheSize = $env:SCCACHE_CACHE_SIZE
$oldCargoIncremental = $env:CARGO_INCREMENTAL
$oldCargoTargetDir = $env:CARGO_TARGET_DIR
$oldRustcWrapper = $env:RUSTC_WRAPPER
$oldRustcWorkspaceWrapper = $env:RUSTC_WORKSPACE_WRAPPER
$oldWindowsMsvcLinker = $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER
$oldWindowsArm64MsvcLinker = $env:CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_LINKER
$hadSccacheBaseDir = Test-Path Env:SCCACHE_BASEDIRS
$hadSccacheCacheSize = Test-Path Env:SCCACHE_CACHE_SIZE
$hadCargoIncremental = Test-Path Env:CARGO_INCREMENTAL
$hadCargoTargetDir = Test-Path Env:CARGO_TARGET_DIR
$hadRustcWrapper = Test-Path Env:RUSTC_WRAPPER
$hadRustcWorkspaceWrapper = Test-Path Env:RUSTC_WORKSPACE_WRAPPER
$hadWindowsMsvcLinker = Test-Path Env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER
$hadWindowsArm64MsvcLinker = Test-Path Env:CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_LINKER
$oldNativeCommandUseErrorActionPreference = Get-Variable -Name PSNativeCommandUseErrorActionPreference -ValueOnly -ErrorAction SilentlyContinue
$hadNativeCommandUseErrorActionPreference = $null -ne (Get-Variable -Name PSNativeCommandUseErrorActionPreference -ErrorAction SilentlyContinue)
$didPushLocation = $false
$locationStackName = "codex-rust-perf-env-$PID"
$exitCode = 1

try {
    $PSNativeCommandUseErrorActionPreference = $false
    # This is not a cache-on/cache-off comparison. The default disables
    # a standard sccache wrapper but keeps other explicit compiler wrappers.
    $env:CARGO_INCREMENTAL = "0"
    $compilerWrapperPolicy = "disable-sccache-preserve-other-explicit-wrappers"
    if ($NoCompilerWrappers) {
        $compilerWrapperPolicy = "disable-all-wrappers"
        Remove-Item Env:SCCACHE_BASEDIRS -ErrorAction SilentlyContinue
        Remove-Item Env:SCCACHE_CACHE_SIZE -ErrorAction SilentlyContinue
        $env:RUSTC_WRAPPER = ""
        $env:RUSTC_WORKSPACE_WRAPPER = ""
    }
    else {
        Set-CodexRustDirectCompilerEnvironment
    }
    Set-CodexRustMsvcLinkerEnvironment

    $cargoTargetDirProof = Format-EnvProofValue -Name "CARGO_TARGET_DIR"
    $useLane = -not [string]::IsNullOrWhiteSpace($CargoTargetLane)
    if ($useLane) {
        $laneName = ConvertTo-SafeCargoLaneName -Value $CargoTargetLane
        $hasExplicitCargoTargetDir = Test-ProgramArgsHaveCargoTargetDir -CommandArgs $ProgramArgs
        if ($hasExplicitCargoTargetDir) {
            $cargoTargetDirProof = "<explicit command argument>"
        }
        else {
            # run-lane may pick a busy lane's suffixed sibling or a
            # CODEX_CARGO_LANES_ROOT location, so the path is unknown here.
            $cargoTargetDirProof = "<run-lane reservation for $laneName>"
        }
        # The Python reservation owner holds .lane-active.lock for the entire
        # child lifetime and injects --target-dir for Cargo build commands.
        # Let the lane owner supply the target path instead of the environment.
        Remove-Item Env:CARGO_TARGET_DIR -ErrorAction SilentlyContinue
        $python = Get-Command python -ErrorAction Stop
        $laneRunner = Join-Path $repoRoot "scripts\build\rust_build_status.py"
        $ProgramArgs = @(
            $python.Source,
            $laneRunner,
            "run-lane",
            "--lane",
            $laneName,
            "--"
        ) + @($ProgramArgs)
    }

    if (-not [string]::IsNullOrWhiteSpace($WorkingDirectory)) {
        Push-Location $WorkingDirectory -StackName $locationStackName
        $didPushLocation = $true
    }

    [Console]::Error.WriteLine(("rustPerfEnv: rustcWrapper={0}; cargoIncremental={1}; sccacheBaseDir={2}; cargoTargetDir={3}; windowsMsvcLinker={4}; windowsArm64MsvcLinker={5}; rustcWorkspaceWrapper={6}; compilerWrapperPolicy={7}" -f `
            (Format-EnvProofValue -Name "RUSTC_WRAPPER"),
            (Format-EnvProofValue -Name "CARGO_INCREMENTAL"),
            (Format-EnvProofValue -Name "SCCACHE_BASEDIRS"),
            $cargoTargetDirProof,
            (Format-EnvProofValue -Name "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER"),
            (Format-EnvProofValue -Name "CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_LINKER"),
            (Format-EnvProofValue -Name "RUSTC_WORKSPACE_WRAPPER"),
            $compilerWrapperPolicy))

    $global:LASTEXITCODE = $null
    $program = $ProgramArgs[0]
    $arguments = @($ProgramArgs | Select-Object -Skip 1)
    $command = $ExecutionContext.InvokeCommand.GetCommand($program, [Management.Automation.CommandTypes]::All)
    if ($command -is [Management.Automation.AliasInfo]) { $command = $command.ResolvedCommand }
    # The lane runner already owns its child. For direct native .exe commands,
    # the shared owner contains descendants and automatically budgets Cargo builds.
    # Keep PowerShell callables and shell-processed scripts in their original scope.
    if (-not $useLane -and $null -ne $command -and $command.CommandType -eq "Application" -and
            [IO.Path]::GetExtension($command.Source) -ieq ".exe") {
        $python = Get-Command python.exe -CommandType Application -ErrorAction Stop | Select-Object -First 1
        $owner = Join-Path $repoRoot "scripts/common/process_owner.py"
        & $python.Source -I -B $owner --parent-pid $PID -- $command.Source @arguments
        $invokeOk = $?
    }
    else {
        & $program @arguments
        $invokeOk = $?
    }
    if ($null -eq $LASTEXITCODE) {
        if ($invokeOk) {
            $exitCode = 0
        }
        else {
            $exitCode = 1
        }
    }
    else {
        $exitCode = $LASTEXITCODE
    }
}
finally {
    if ($didPushLocation) {
        Pop-Location -StackName $locationStackName
    }
    Restore-ProcessEnvironmentVariable -Name "SCCACHE_BASEDIRS" -Value $oldSccacheBaseDir -WasSet $hadSccacheBaseDir
    Restore-ProcessEnvironmentVariable -Name "SCCACHE_CACHE_SIZE" -Value $oldSccacheCacheSize -WasSet $hadSccacheCacheSize
    Restore-ProcessEnvironmentVariable -Name "CARGO_INCREMENTAL" -Value $oldCargoIncremental -WasSet $hadCargoIncremental
    Restore-ProcessEnvironmentVariable -Name "CARGO_TARGET_DIR" -Value $oldCargoTargetDir -WasSet $hadCargoTargetDir
    Restore-ProcessEnvironmentVariable -Name "RUSTC_WRAPPER" -Value $oldRustcWrapper -WasSet $hadRustcWrapper
    Restore-ProcessEnvironmentVariable -Name "RUSTC_WORKSPACE_WRAPPER" -Value $oldRustcWorkspaceWrapper -WasSet $hadRustcWorkspaceWrapper
    Restore-ProcessEnvironmentVariable -Name "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER" -Value $oldWindowsMsvcLinker -WasSet $hadWindowsMsvcLinker
    Restore-ProcessEnvironmentVariable -Name "CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_LINKER" -Value $oldWindowsArm64MsvcLinker -WasSet $hadWindowsArm64MsvcLinker
    if ($hadNativeCommandUseErrorActionPreference) {
        $PSNativeCommandUseErrorActionPreference = $oldNativeCommandUseErrorActionPreference
    }
    else {
        Remove-Variable -Name PSNativeCommandUseErrorActionPreference -ErrorAction SilentlyContinue
    }
}

exit $exitCode
