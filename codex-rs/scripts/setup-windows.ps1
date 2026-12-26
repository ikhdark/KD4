<#
  Setup script for building codex-rs on Windows.

  What it does:
  - Installs Rust toolchain (via winget rustup) and required components
  - Installs Visual Studio 2022 Build Tools (MSVC + Windows SDK)
  - Installs helpful CLIs used by the repo: git, ripgrep (rg), just, cmake
  - Makes Cargo, Git, CMake, and LLVM available to the setup process
  - Builds the workspace (cargo build)

  Usage:
    - Right-click PowerShell and "Run as Administrator" (VS Build Tools require elevation)
    - From the codex-rs workspace directory, run:
        powershell -ExecutionPolicy Bypass -File scripts/setup-windows.ps1

  Notes:
    - This workstation setup is separate from just install. Just workflows also require Python and pwsh.
    - Requires winget (Windows Package Manager) when a prerequisite needs installation.
    - Reruns reuse available tools and complete Visual Studio installations.
    - Use -HostOnly to omit extra MSVC target toolchains; the default still
      installs x64, ARM64, and ARM64EC support.
#>

param(
  [switch] $SkipBuild,
  [switch] $HostOnly
)

$ErrorActionPreference = 'Stop'

function Ensure-Command($Name) {
  $exists = Get-Command $Name -ErrorAction SilentlyContinue
  return $null -ne $exists
}

function Add-SetupPath([string] $Directory) {
  if (-not (($env:Path -split ';') -contains $Directory)) {
    $env:Path = if ($env:Path) { "$env:Path;$Directory" } else { $Directory }
  }
}

function Add-CargoBinToPath() {
  # rustup installs into CARGO_HOME when it is set (for example scoop-managed homes).
  $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE ".cargo" }
  $cargoBin = Join-Path $cargoHome "bin"
  if (Test-Path -LiteralPath $cargoBin -PathType Container) {
    Add-SetupPath $cargoBin
  }
}

function Resolve-SetupApplication([string] $Name, [string[]] $FallbackDirectories = @()) {
  $application = Get-Command $Name -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
  if ($application) { return $application }

  # A prerequisite installer can update the registry PATH without updating this process.
  # Import only the directory containing the requested application, not the entire PATH.
  $directories = @()
  foreach ($scope in 'Machine', 'User') {
    $directories += ([Environment]::GetEnvironmentVariable('Path', $scope) -split ';')
  }
  foreach ($directory in ($directories + $FallbackDirectories)) {
    if (-not $directory) { continue }
    $directory = [Environment]::ExpandEnvironmentVariables($directory.Trim().Trim('"'))
    if (-not [IO.Path]::IsPathRooted($directory)) { continue }
    if (Test-Path -LiteralPath (Join-Path $directory $Name) -PathType Leaf -ErrorAction SilentlyContinue) {
      Add-SetupPath $directory
      $application = Get-Command $Name -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
      if ($application) { return $application }
    }
  }
}

function Get-ProgramToolDirectories([string] $Subdirectory) {
  $roots = @($env:ProgramW6432, $env:ProgramFiles, [Environment]::GetEnvironmentVariable('ProgramFiles(x86)'))
  if ($env:LOCALAPPDATA) { $roots += Join-Path $env:LOCALAPPDATA 'Programs' }
  foreach ($root in ($roots | Where-Object { $_ } | Select-Object -Unique)) {
    Join-Path $root $Subdirectory
  }
}

function Ensure-UserPathContains([string] $Segment) {
  try {
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    if ($null -eq $userPath) { $userPath = '' }
    $parts = $userPath.Split(';') | Where-Object { $_ -ne '' }
    if (-not ($parts -contains $Segment)) {
      $newPath = if ($userPath) { "$userPath;$Segment" } else { $Segment }
      [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
    }
  } catch {}
}

function Ensure-EnvDefault([string] $Name, [string] $Value) {
  # Honor Process > User > Machine > the setup default.
  $processValue = [Environment]::GetEnvironmentVariable($Name, 'Process')
  $userValue = $null
  $machineValue = $null
  try {
    $userValue = [Environment]::GetEnvironmentVariable($Name, 'User')
    $machineValue = [Environment]::GetEnvironmentVariable($Name, 'Machine')
    if (-not $userValue -and -not $machineValue) {
      [Environment]::SetEnvironmentVariable($Name, $Value, 'User')
    }
  } catch {}
  if (-not $processValue) {
    $effective = if ($userValue) { $userValue } elseif ($machineValue) { $machineValue } else { $Value }
    [Environment]::SetEnvironmentVariable($Name, $effective, 'Process')
  }
}

function Assert-LastExitCode([string] $Description) {
  if ($LASTEXITCODE -ne 0) {
    throw "$Description failed with exit code $LASTEXITCODE"
  }
}

function Install-WingetPackage([string] $Id, [string[]] $PackageArgs = @()) {
  if (-not (Ensure-Command 'winget')) {
    throw "winget is required to install $Id. Please update to the latest Windows 10/11 or install winget."
  }
  # Accept agreements up-front for non-interactive installs.
  $wingetArgs = @('--accept-package-agreements', '--accept-source-agreements', '-e')
  # PowerShell 7 may otherwise throw before we can handle winget's no-op results.
  $PSNativeCommandUseErrorActionPreference = $false
  winget install @WingetArgs --id $Id @PackageArgs | Out-Host
  # UPDATE_NOT_APPLICABLE (installed package), PACKAGE_ALREADY_INSTALLED,
  # and INSTALL_ALREADY_INSTALLED are expected on reruns.
  if ($LASTEXITCODE -in 0x8A15002B, 0x8A150061, 0x8A15010D) { return }
  if ($LASTEXITCODE -in 0x8A150109, 0x8A15010A, 0x8A15010B) {
    throw "winget install $Id requires a restart (exit code $LASTEXITCODE). Restart Windows and rerun setup."
  }
  Assert-LastExitCode "winget install $Id"
}

function Ensure-WingetApplication([string] $Id, [string] $Name, [string[]] $FallbackDirectories = @()) {
  if (Resolve-SetupApplication $Name $FallbackDirectories) {
    Write-Host "-- Using existing $Name" -ForegroundColor DarkCyan
    return
  }
  Write-Host "-- Installing $Id" -ForegroundColor DarkCyan
  Install-WingetPackage $Id
  if (-not (Resolve-SetupApplication $Name $FallbackDirectories)) {
    throw "$Name is not available after $Id setup. Open a new terminal and rerun setup; if it is still missing, repair the installation."
  }
}

function Find-VSInstallation([string] $VsWhere, [string[]] $Filters, [string[]] $Components = @()) {
  if (-not (Test-Path -LiteralPath $VsWhere -PathType Leaf)) { return }
  $queryArgs = @($Filters)
  if ($Components.Count -gt 0) { $queryArgs += @('-requires') + $Components }
  $PSNativeCommandUseErrorActionPreference = $false
  $paths = & $VsWhere @queryArgs -property installationPath
  Assert-LastExitCode "Visual Studio discovery ($VsWhere)"
  $paths | Where-Object { $_ }
}

function Find-VSInstallationWithSdk([string] $VsWhere, [string[]] $Filters, [string[]] $Components, [string[]] $SdkComponents) {
  foreach ($sdk in $SdkComponents) {
    $instPath = Find-VSInstallation $VsWhere $Filters ($Components + $sdk)
    if ($instPath) { return @{ Path = $instPath; Sdk = $sdk } }
  }
}

function Select-VSInstallation([string] $VsWhere, [string[]] $Components, [string[]] $SdkComponents, [string] $HostComponent, [switch] $AfterInstall) {
  $anyVersion = @('-latest', '-products', '*')
  $vs2022 = $anyVersion + @('-version', '[17.0,18.0)')
  # Prefer a complete instance over making changes to a partial one.
  foreach ($filters in @($vs2022, $anyVersion)) {
    $instance = Find-VSInstallationWithSdk $VsWhere $filters $Components $SdkComponents
    if ($instance) {
      $instance.HasComponents = $true
      return $instance
    }
  }

  # Preserve the preference for repairing an existing 2022 installation.
  $instance = Find-VSInstallationWithSdk $VsWhere $vs2022 @($HostComponent) $SdkComponents
  if ($instance) {
    $instance.HasComponents = $false
    return $instance
  }
  $instPath = Find-VSInstallation $VsWhere $vs2022 @($HostComponent)
  if (-not $instPath) {
    $instPath = Find-VSInstallation $VsWhere @('-latest', '-all', '-products', 'Microsoft.VisualStudio.Product.BuildTools', '-version', '[17.0,18.0)')
  }
  if ($instPath) { return @{ Path = $instPath; Sdk = $SdkComponents[0]; HasComponents = $false } }

  # Reuse a newer installation with native tools and a compatible SDK when
  # only additional target compilers are missing. Do not install another IDE.
  $instance = Find-VSInstallationWithSdk $VsWhere $anyVersion @($HostComponent) $SdkComponents
  if ($instance) {
    $instance.HasComponents = $false
    return $instance
  }
  if ($AfterInstall) {
    $instPath = Find-VSInstallation $VsWhere $anyVersion @($HostComponent)
    if ($instPath) { return @{ Path = $instPath; Sdk = $SdkComponents[0]; HasComponents = $false } }
  }
}

function Ensure-VSComponents([string[]] $Components, [string[]] $SdkComponents, [string] $HostComponent) {
  $installerRoot = Join-Path ([Environment]::GetEnvironmentVariable('ProgramFiles(x86)')) 'Microsoft Visual Studio\Installer'
  $vswhere = Join-Path $installerRoot 'vswhere.exe'
  $instance = Select-VSInstallation $vswhere $Components $SdkComponents $HostComponent
  if (-not $instance) {
    $installComponents = $Components + $SdkComponents[0]
    $vsOverride = @('--quiet', '--wait', '--norestart', '--nocache', '--add', 'Microsoft.VisualStudio.Workload.VCTools')
    foreach ($component in $installComponents) { $vsOverride += @('--add', $component) }
    Write-Host "-- Installing Visual Studio Build Tools: $($installComponents -join ', ')" -ForegroundColor DarkCyan
    Install-WingetPackage 'Microsoft.VisualStudio.2022.BuildTools' -PackageArgs @('--override', ($vsOverride -join ' '))
    if (-not (Test-Path -LiteralPath $vswhere -PathType Leaf)) {
      throw "Visual Studio discovery tool is missing after Build Tools setup: $vswhere"
    }
    $instance = Select-VSInstallation $vswhere $Components $SdkComponents $HostComponent -AfterInstall
  }
  if (-not $instance) { throw 'No Visual Studio instance was found for MSVC setup.' }

  $instPath = $instance.Path
  $Components += $instance.Sdk
  $vsDevCmd = Join-Path $instPath 'Common7\Tools\VsDevCmd.bat'
  if (-not $instance.HasComponents -or -not (Test-Path -LiteralPath $vsDevCmd -PathType Leaf)) {
    # Use the documented automation entry point rather than the UI launcher.
    $vsInstaller = Join-Path $installerRoot 'setup.exe'
    if (-not (Test-Path -LiteralPath $vsInstaller -PathType Leaf)) {
      throw "Visual Studio installer is missing and cannot configure $($instPath): $vsInstaller"
    }
    $installerArgs = @('modify', '--installPath', ('"{0}"' -f $instPath), '--quiet', '--norestart', '--nocache')
    foreach ($component in $Components) { $installerArgs += @('--add', $component) }
    Write-Host "-- Ensuring VS components at $($instPath): $($Components -join ', ')" -ForegroundColor DarkCyan
    # The setup.exe automation entry point does not support --wait.
    $operation = Start-Process -FilePath $vsInstaller -ArgumentList $installerArgs -PassThru -Wait
    if ($operation.ExitCode -in 1641, 3010) {
      throw "Visual Studio modify requires a restart (exit code $($operation.ExitCode)). Restart Windows and rerun setup."
    }
    if ($operation.ExitCode -ne 0) { throw "Visual Studio modify failed with exit code $($operation.ExitCode)" }
    $readyPaths = @(Find-VSInstallation $vswhere @('-products', '*') $Components)
    if ($instPath -notin $readyPaths -or -not (Test-Path -LiteralPath $vsDevCmd -PathType Leaf)) {
      throw "Visual Studio setup did not make the requested MSVC and SDK components available at $instPath"
    }
  } else {
    Write-Host "-- Using existing Visual Studio components at $instPath" -ForegroundColor DarkCyan
  }
  return $instPath
}

function Enter-VsDevShell([string] $InstallationPath, [string] $Architecture) {
  $vsDevCmd = Join-Path $InstallationPath 'Common7\Tools\VsDevCmd.bat'
  if (-not (Test-Path -LiteralPath $vsDevCmd -PathType Leaf)) {
    throw "Visual Studio developer command is missing: $vsDevCmd"
  }

  $marker = '__CODEX_VS_ENVIRONMENT__'
  $devCmdStr = ('call "{0}" -no_logo -arch={1} -host_arch={1} && echo {2}&& set' -f $vsDevCmd, $Architecture, $marker)
  $PSNativeCommandUseErrorActionPreference = $false
  $envLines = & cmd.exe /d /c $devCmdStr
  Assert-LastExitCode "Visual Studio developer command ($vsDevCmd)"
  $foundEnvironment = $false
  foreach ($line in $envLines) {
    if (-not $foundEnvironment) {
      $foundEnvironment = ($line -eq $marker)
      continue
    }
    if ($line -match '^([^=]+)=(.*)$') {
      [Environment]::SetEnvironmentVariable($matches[1], $matches[2], 'Process')
    }
  }

  if (-not $foundEnvironment -or $env:VSCMD_ARG_TGT_ARCH -ne $Architecture -or
      -not $env:VSINSTALLDIR -or $env:VSINSTALLDIR.TrimEnd('\') -ne $InstallationPath.TrimEnd('\') -or
      -not $env:VCToolsInstallDir) {
    throw "Visual Studio did not initialize an $Architecture developer environment for $InstallationPath"
  }
  $hostTools = Join-Path $env:VCToolsInstallDir "bin\Host$Architecture\$Architecture"
  foreach ($tool in 'cl.exe', 'link.exe') {
    $command = Get-Command $tool -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $command -or $command.Source -ne (Join-Path $hostTools $tool)) {
      throw "The selected Visual Studio $Architecture developer environment did not make $tool available from $hostTools"
    }
  }
  if (-not $env:WindowsSdkDir -or -not $env:WindowsSDKVersion -or
      -not (Test-Path -LiteralPath (Join-Path $env:WindowsSdkDir "Lib\$($env:WindowsSDKVersion.TrimEnd('\'))\um\$Architecture\kernel32.lib") -PathType Leaf)) {
    throw "The selected Visual Studio $Architecture developer environment did not make the Windows SDK available."
  }
}

function Read-WorkspaceRustToolchain([string]$ManifestPath) {
  # Bootstrap has no project Python dependency. Accept the manifest's simple
  # string/array TOML schema explicitly and fail rather than guessing on drift.
  $section = ''
  $values = @{}
  foreach ($line in [IO.File]::ReadAllLines($ManifestPath)) {
    $line = $line.Trim()
    if (-not $line -or $line.StartsWith('#')) { continue }
    if ($line -match '^\[([A-Za-z_-]+)\]$') { $section = $Matches[1]; continue }
    if ($section -ne 'toolchain' -or $line -notmatch '^(channel|profile|components)\s*=\s*(.+)$') {
      throw "Unsupported Rust toolchain declaration: $line"
    }
    $key, $value = $Matches[1], $Matches[2]
    if ($values.ContainsKey($key)) { throw "Duplicate toolchain key: $key" }
    if ($key -eq 'components') {
      if (-not $value.StartsWith('[')) { throw 'toolchain.components must be an array' }
      $components = ConvertFrom-Json -InputObject $value -ErrorAction Stop
      $values[$key] = @($components)
    }
    else { $values[$key] = ConvertFrom-Json -InputObject $value -ErrorAction Stop }
  }
  if ($values['channel'] -isnot [string] -or $values['channel'] -notmatch '^[A-Za-z0-9_.-]+$' -or
      $values['profile'] -isnot [string] -or $values['profile'] -notin @('minimal', 'default', 'complete') -or
      $values['components'] -isnot [array] -or $values['components'].Count -eq 0) {
    throw "Invalid workspace Rust toolchain manifest: $ManifestPath"
  }
  foreach ($component in $values['components']) {
    if ($component -isnot [string] -or $component -notmatch '^[A-Za-z0-9_-]+$') { throw "Invalid Rust component" }
  }
  return $values
}
# Preflight the local manifest before any prerequisite installation can run.
$workspaceToolchain = Read-WorkspaceRustToolchain (Join-Path $PSScriptRoot '..\rust-toolchain.toml')
$toolchain = $workspaceToolchain['channel']
$toolchainProfile = $workspaceToolchain['profile']
$toolchainComponents = $workspaceToolchain['components']

Write-Host "==> Ensuring Windows build prerequisites" -ForegroundColor Cyan

# Default to the existing cross-toolchain support, or request just native tools.
$arch = if ($env:PROCESSOR_ARCHITEW6432 -eq 'ARM64' -or $env:PROCESSOR_ARCHITECTURE -eq 'ARM64') { 'arm64' } else { 'x64' }
$x64Component = 'Microsoft.VisualStudio.Component.VC.Tools.x86.x64'
$arm64Component = 'Microsoft.VisualStudio.Component.VC.Tools.ARM64'
$hostComponent = if ($arch -eq 'arm64') { $arm64Component } else { $x64Component }
# Keep 22000 for a fresh VS 2022 install; also accept a registered 26100 SDK.
# Keep the KD Package Updates prerequisite inventory aligned with these IDs.
$sdkComponents = @('Microsoft.VisualStudio.Component.Windows11SDK.22000', 'Microsoft.VisualStudio.Component.Windows11SDK.26100')
$components = @($hostComponent)
if (-not $HostOnly) {
  $components += if ($arch -eq 'arm64') { $x64Component } else { $arm64Component }
  $components += 'Microsoft.VisualStudio.Component.VC.Tools.ARM64EC'
}
$vsInstallation = Ensure-VSComponents $components $sdkComponents $hostComponent

Add-CargoBinToPath
if (-not (Resolve-SetupApplication 'rustup.exe') -or -not (Resolve-SetupApplication 'cargo.exe')) {
  Write-Host "-- Installing rustup" -ForegroundColor DarkCyan
  Install-WingetPackage 'Rustlang.Rustup'
  Add-CargoBinToPath
}

$gitDirectories = @(Get-ProgramToolDirectories 'Git\cmd')
$cmakeDirectories = @(Get-ProgramToolDirectories 'CMake\bin')
$wingetLinkDirectories = @()
if ($env:LOCALAPPDATA) { $wingetLinkDirectories += Join-Path $env:LOCALAPPDATA 'Microsoft\WinGet\Links' }
if ($env:ProgramFiles) { $wingetLinkDirectories += Join-Path $env:ProgramFiles 'WinGet\Links' }
Ensure-WingetApplication 'Git.Git' 'git.exe' $gitDirectories
Ensure-WingetApplication 'BurntSushi.ripgrep.MSVC' 'rg.exe' $wingetLinkDirectories
Ensure-WingetApplication 'Casey.Just' 'just.exe' $wingetLinkDirectories
Ensure-WingetApplication 'Kitware.CMake' 'cmake.exe' $cmakeDirectories

# Ensure rustup and cargo are both available after installation.
if (-not (Resolve-SetupApplication 'cargo.exe')) {
  # Some shells need a re-login; attempt to source cargo.env if present.
  $cargoEnv = Join-Path $env:USERPROFILE ".cargo\env"
  if (Test-Path $cargoEnv) { . $cargoEnv }
  Add-CargoBinToPath
}
if (-not (Resolve-SetupApplication 'cargo.exe') -or -not (Resolve-SetupApplication 'rustup.exe')) {
  throw "cargo or rustup not found in PATH after rustup install. Please open a new terminal and re-run the script."
}

Write-Host "==> Configuring Rust toolchain per rust-toolchain.toml" -ForegroundColor Cyan
& rustup toolchain install $toolchain --profile $toolchainProfile | Out-Host
Assert-LastExitCode "rustup toolchain install $toolchain"
& rustup default $toolchain | Out-Host
Assert-LastExitCode "rustup default $toolchain"
& rustup component add @toolchainComponents --toolchain $toolchain | Out-Host
Assert-LastExitCode "rustup component add"

# LLVM/Clang (some crates/bindgen require clang/libclang).
function Find-LLVMBin([string[]] $Directories) {
  foreach ($directory in $Directories) {
    if ($directory -and (Test-Path -LiteralPath (Join-Path $directory 'clang.exe') -PathType Leaf) -and
        (Test-Path -LiteralPath (Join-Path $directory 'clang++.exe') -PathType Leaf) -and
        (Test-Path -LiteralPath (Join-Path $directory 'libclang.dll') -PathType Leaf)) {
      return $directory
    }
  }
}

$llvmDirectories = @(Get-ProgramToolDirectories 'LLVM\bin')
$clang = Resolve-SetupApplication 'clang.exe' $llvmDirectories
$llvmBin = Find-LLVMBin ($llvmDirectories + @(if ($clang) { Split-Path -Parent $clang.Source }))
if (-not $llvmBin) {
  Write-Host "-- Installing LLVM/Clang" -ForegroundColor DarkCyan
  Install-WingetPackage 'LLVM.LLVM'
  $clang = Resolve-SetupApplication 'clang.exe' $llvmDirectories
  $llvmBin = Find-LLVMBin ($llvmDirectories + @(if ($clang) { Split-Path -Parent $clang.Source }))
}
if (-not $llvmBin) {
  # Preserve the standard install's PATH/compiler defaults even when only
  # part of the LLVM distribution is present.
  $llvmBin = $llvmDirectories | Where-Object { Test-Path -LiteralPath $_ -PathType Container } | Select-Object -First 1
}
if ($llvmBin) {
  Add-SetupPath $llvmBin
  if ($llvmBin -in $llvmDirectories) { Ensure-UserPathContains $llvmBin }
  Ensure-EnvDefault -Name 'LIBCLANG_PATH' -Value $llvmBin
  $clangExe = Join-Path $llvmBin 'clang.exe'
  $clangxx = Join-Path $llvmBin 'clang++.exe'
  if (Test-Path -LiteralPath $clangExe -PathType Leaf) { Ensure-EnvDefault -Name 'CC' -Value $clangExe }
  if (Test-Path -LiteralPath $clangxx -PathType Leaf) { Ensure-EnvDefault -Name 'CXX' -Value $clangxx }
}

if ($SkipBuild) {
  Write-Host "==> Skipping cargo build (SkipBuild specified)" -ForegroundColor Yellow
  exit 0
}

# Validate the environment that this process will actually give to Cargo.
Enter-VsDevShell $vsInstallation $arch
if (-not (Resolve-SetupApplication 'git.exe' $gitDirectories)) {
  throw 'git.exe is not available to the workspace build after Git setup.'
}
if (-not (Resolve-SetupApplication 'cmake.exe' $cmakeDirectories)) {
  throw 'cmake.exe is not available to the workspace build after CMake setup.'
}

Write-Host "==> Building workspace (cargo build)" -ForegroundColor Cyan
pushd "$PSScriptRoot\.." | Out-Null
try {
  # Both global flag variables suppress the configured target rustflags.
  # Remove them (even an empty value overrides the target table) for this build.
  Remove-Item Env:RUSTFLAGS, Env:CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue
  # The VS developer environment entered above persists for this process.
  $cargo = 'cargo'
  $rustEnv = Join-Path $PSScriptRoot '..\..\scripts\build\common-rust-env.ps1'
  if (Test-Path -LiteralPath $rustEnv -PathType Leaf) {
    . $rustEnv
    $cargo = Get-CodexRustCargoPath
    if (-not $cargo) { throw 'cargo.exe is not available to the workspace build.' }
  }
  & $cargo build
  Assert-LastExitCode "cargo build"
}
finally {
  popd | Out-Null
}

Write-Host "==> Build complete" -ForegroundColor Green
