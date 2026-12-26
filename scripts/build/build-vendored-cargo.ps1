# Build the pinned upstream Cargo with an already-installed matching Windows toolchain.
#Requires -Version 7.1
param()

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if ($args.Count -ne 0) {
    throw 'This entrypoint takes no arguments; it only builds the pinned Cargo into its KD4 scratch directory.'
}
if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) {
    throw 'The KD4 Cargo entrypoint only supports Windows.'
}

$repo = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../..'))
$scratch = Join-Path $repo '.scratch'
$output = Join-Path $scratch 'vendored-cargo-3acc79c0c'
$commit = '3acc79c0c841844675bc53a605922dbfc441e750'
$release = '1.100.1'

$archiveDigest = 'f2893d0562f9445fb2510f84ead290919f80b978e38432d91615b70f5033bf41'
$archiveName = "cargo-$commit.tar.gz"
$archive = Join-Path $scratch $archiveName

function Assert-PlainDirectory([string]$Path) {
    if ([IO.File]::Exists($Path)) { throw "Expected a directory: $Path" }
    $item = Get-Item -LiteralPath $Path -Force -ErrorAction SilentlyContinue
    if ($null -ne $item -and (!$item.PSIsContainer -or
            ($item.Attributes -band [IO.FileAttributes]::ReparsePoint))) {
        throw "Refusing non-directory or reparse point: $Path"
    }
}
function Assert-NotReparsePoint([string]$Path) {
    $item = Get-Item -LiteralPath $Path -Force -ErrorAction SilentlyContinue
    if ($null -ne $item -and ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "Refusing reparse point in Cargo bootstrap: $Path"
    }
}

# Cargo and upstream build scripts can write arbitrarily deep in target,
# cargo-home and temp. Keep the full indirect-path guard under custody.
function Assert-CargoOutputTree {
    $pending = [Collections.Generic.Stack[string]]::new()
    $pending.Push($output)
    while ($pending.Count -gt 0) {
        foreach ($item in (Get-ChildItem -LiteralPath ($pending.Pop()) -Force)) {
            if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
                throw "Refusing reparse point in Cargo output: $($item.FullName)"
            }
            if ($item.PSIsContainer) { $pending.Push($item.FullName) }
        }
    }
}

Assert-PlainDirectory $repo
Assert-PlainDirectory $scratch
Assert-PlainDirectory $output

$rustup = (Get-Command rustup.exe -CommandType Application | Select-Object -First 1).Source
function Find-InstalledTool([string]$Toolchain, [string]$Name) {
    # Rustup is only a locator here. Do not provision or update a toolchain.
    $autoInstall = [Environment]::GetEnvironmentVariable('RUSTUP_AUTO_INSTALL', 'Process')
    $PSNativeCommandUseErrorActionPreference = $false
    try {
        $env:RUSTUP_AUTO_INSTALL = '0'
        $path = & $rustup which --toolchain $Toolchain $Name 2>$null
        $code = $LASTEXITCODE
    } finally {
        [Environment]::SetEnvironmentVariable('RUSTUP_AUTO_INSTALL', $autoInstall, 'Process')
    }
    if ($code -ne 0) { return $null }
    if ($path -isnot [string] -or
            ![IO.Path]::IsPathRooted($path) -or
            [IO.Path]::GetFileName($path) -ne "$Name.exe" -or
            ![IO.File]::Exists($path)) {
        throw "Rustup returned an invalid $Name executable for $Toolchain."
    }
    $path
}

$toolchain = $release
$cargo = Find-InstalledTool $toolchain 'cargo'
$rustc = Find-InstalledTool $toolchain 'rustc'
if (!$cargo -or !$rustc) {
    # Some installations have the pinned pair under stable but not as a
    # separate numeric toolchain. Either label must pass the same checks below.
    $toolchain = 'stable'
    $cargo = Find-InstalledTool $toolchain 'cargo'
    $rustc = Find-InstalledTool $toolchain 'rustc'
}
if (!$cargo -or !$rustc) {
    throw "No installed Cargo/rustc pair found for the required release $release; nothing was installed."
}
if ([IO.Path]::GetDirectoryName($cargo) -ne [IO.Path]::GetDirectoryName($rustc)) {
    throw 'Bootstrap Cargo and rustc are not from the same toolchain.'
}
$bootstrap = & $cargo --version --verbose
if ($LASTEXITCODE -ne 0 -or $bootstrap -notcontains "commit-hash: $commit" -or
        $bootstrap -notcontains "release: $release") {
    throw 'Cargo from the installed Rustup toolchain does not match the vendored pin.'
}
$hosts = @($bootstrap | Where-Object { $_ -match '^host: (x86_64|aarch64)-pc-windows-msvc$' })
if ($hosts.Count -ne 1) { throw 'Expected a Windows MSVC Rustup host.' }
$triple = $hosts[0].Substring(6)
$compiler = & $rustc --version --verbose
if ($LASTEXITCODE -ne 0 -or $compiler -notcontains "release: $release" -or
        $compiler -notcontains "host: $triple") {
    throw "Installed rustc from $toolchain does not match the pinned release and host."
}
$lld = (Get-Command lld-link.exe -CommandType Application -ErrorAction SilentlyContinue |
    Select-Object -First 1)
$linkerKey = 'CARGO_TARGET_' + $triple.Replace('-', '_').ToUpperInvariant() + '_LINKER'

$python = (Get-Command python.exe -CommandType Application | Select-Object -First 1).Source

[void][IO.Directory]::CreateDirectory($output)
$marker = Join-Path $output 'source-commit.txt'
Assert-NotReparsePoint $marker
if (!(Test-Path -LiteralPath $marker)) {
    if (@(Get-ChildItem -LiteralPath $output -Force).Count -ne 0) {
        throw "Refusing to use an unowned Cargo output: $output"
    }
    $file = [IO.File]::Open($marker, [IO.FileMode]::CreateNew)
    try {
        $writer = [IO.StreamWriter]::new($file)
        try { $writer.WriteLine($commit) } finally { $writer.Dispose() }
    } finally { $file.Dispose() }
}
if (!(Test-Path -LiteralPath $marker -PathType Leaf) -or
        [IO.File]::ReadAllText($marker).Trim() -cne $commit) {
    throw "Refusing to use an unrelated Cargo output: $output"
}

# Keep the owned source and block reuse of target/cargo-home if the launcher
# does not observe the process owner's settlement (including interruption).
$owner = Join-Path $repo 'scripts/common/process_owner.py'
$inFlight = Join-Path $output 'bootstrap-in-flight.txt'
$cleanupFailed = Join-Path $output 'bootstrap-cleanup-unconfirmed.txt'

function Invoke-BootstrapOwnedCommand([string[]]$Command) {
    $state = [IO.File]::Open($inFlight, 'CreateNew', 'Write', 'None')
    try {
        $data = [Text.Encoding]::UTF8.GetBytes("$ownedStage`n$($Command[0])`n")
        $state.Write($data)
    } finally { $state.Dispose() }

    # Inspect the owner's explicit failure marker even on a nonzero exit.
    # A thrown/interrupted launch leaves the in-flight marker in place.
    $PSNativeCommandUseErrorActionPreference = $false
    & $python -I -B $owner --parent-pid $PID --cleanup-failed-marker $cleanupFailed -- @Command
    $code = $LASTEXITCODE
    if (Test-Path -LiteralPath $cleanupFailed) {
        throw "Cargo bootstrap cleanup is unconfirmed; inspect the job and retained source: $inFlight"
    }
    [IO.File]::Delete($inFlight)
    if ($code -ne 0) { throw "$($Command[0]) exited $code." }
}

$ownedStage = $null
$leasePath = Join-Path $output 'build.lock'
Assert-NotReparsePoint $leasePath
$lease = [IO.File]::Open($leasePath, 'OpenOrCreate', 'ReadWrite', 'None')
try {
    if ((Test-Path -LiteralPath $inFlight) -or (Test-Path -LiteralPath $cleanupFailed)) {
        throw "Cargo bootstrap cleanup is unconfirmed; inspect the job and retained source: $inFlight"
    }
    Assert-CargoOutputTree
    # Cargo honors environment and ancestor config even with --manifest-path.
    # Build in the target-owned directory and reject unrelated ancestor config.
    $ancestor = [IO.DirectoryInfo]::new($output)
    while ($null -ne $ancestor) {
        foreach ($config in @('.cargo/config.toml', '.cargo/config')) {
            if (Test-Path -LiteralPath (Join-Path $ancestor.FullName $config)) {
                throw "Refusing unrelated Cargo config under $($ancestor.FullName)."
            }
        }
        $ancestor = $ancestor.Parent
    }
    $cargoHome = Join-Path $output 'cargo-home'
    foreach ($config in @('config.toml', 'config', 'credentials.toml', 'credentials')) {
        if (Test-Path -LiteralPath (Join-Path $cargoHome $config)) {
            throw "Refusing Cargo home config or credentials under $cargoHome."
        }
    }
    $target = Join-Path $output 'target'
    $temp = Join-Path $output 'temp'
    [void][IO.Directory]::CreateDirectory($temp)
    $buildEnvironment = @{
        CARGO_HOME = $cargoHome
        CARGO_TARGET_DIR = $target
        CARGO_BUILD_BUILD_DIR = $target
        RUSTC = $rustc
        RUSTUP_AUTO_INSTALL = '0'
        CFG_RELEASE = $release
        CFG_RELEASE_CHANNEL = 'stable'
        TEMP = $temp
        TMP = $temp
    }
    if ($null -ne $lld) { $buildEnvironment[$linkerKey] = $lld.Source }
    # Hold the authenticated input open without write/delete sharing through
    # extraction. Never rewrite, filter, or treat arbitrary local trees as upstream.
    if (!(Test-Path -LiteralPath $archive -PathType Leaf)) {
        $incoming = Join-Path $scratch ([IO.Path]::GetRandomFileName())
        $download = [IO.File]::Open($incoming, 'CreateNew', 'ReadWrite', 'None')
        try {
            $client = [Net.Http.HttpClient]::new()
            $deadline = [Threading.CancellationTokenSource]::new([TimeSpan]::FromMinutes(2))
            try {
                $client.Timeout = [Threading.Timeout]::InfiniteTimeSpan
                $response = $client.GetAsync("https://codeload.github.com/rust-lang/cargo/tar.gz/$commit",
                    [Net.Http.HttpCompletionOption]::ResponseHeadersRead, $deadline.Token).GetAwaiter().GetResult()
                try {
                    [void]$response.EnsureSuccessStatusCode()
                    [void]$response.Content.CopyToAsync($download, $deadline.Token).GetAwaiter().GetResult()
                } finally { $response.Dispose() }
            } finally {
                $deadline.Dispose()
                $client.Dispose()
            }
            $download.Position = 0
            if ([Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($download)) -ne $archiveDigest) {
                throw "Cargo upstream download does not match its SHA-256."
            }
            $download.Dispose()
            try { [IO.File]::Move($incoming, $archive) }
            catch [IO.IOException] { if (![IO.File]::Exists($archive)) { throw } }
        } finally {
            $download.Dispose()
            [IO.File]::Delete($incoming)
        }
    }
    if ((Get-Item -LiteralPath $archive -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) {
        throw "Refusing reparse point for Cargo archive: $archive"
    }
    $sealed = [IO.File]::Open($archive, 'Open', 'Read', 'Read')
    try {
        if ([Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($sealed)) -ne $archiveDigest) {
            throw "Cargo upstream archive does not match its SHA-256: $archive"
        }
        $stage = Join-Path $scratch "cargo-source-$([Guid]::NewGuid().ToString('N'))"
        New-Item -Path $stage -ItemType Directory -ErrorAction Stop | Out-Null
        $ownedStage = $stage
        $tar = Join-Path ([Environment]::SystemDirectory) 'tar.exe'
        Invoke-BootstrapOwnedCommand @($tar, '-xzf', $archive, '-C', $stage)
        $source = Join-Path $stage "cargo-$commit"
        # Cargo's upstream build.rs supports this Rust distribution metadata
        # sidecar; it is not part of the GitHub archive or a change to its files.
        $info = [IO.File]::Open((Join-Path $source 'git-commit-info'), 'CreateNew', 'Write', 'None')
        try {
            $metadata = [Text.Encoding]::ASCII.GetBytes("$commit`n$($commit.Substring(0, 8))`n2026-11-05`n")
            $info.Write($metadata)
        } finally { $info.Dispose() }
        Write-Host ('Verified upstream: {0} SHA-256 {1}' -f $archive, $archiveDigest)
        Write-Host ('Build source: {0}' -f $source)
        & (Join-Path $PSScriptRoot 'apply-vendored-cargo-fixes.ps1') -Source $source
    } finally { $sealed.Dispose() }

    $manifest = Join-Path $source 'Cargo.toml'
    $artifact = Join-Path (Join-Path $target $triple) 'release/cargo.exe'
    $arguments = @('build', '--locked', '--release', '--target', $triple, '--features', 'all-static',
        '--package', 'cargo', '--bin', 'cargo', '--manifest-path', $manifest, '--target-dir', $target)

    # Change only the build process's inherited settings; restore the caller's
    # environment even if the build fails. Do not edit PATH or Rustup state.
    $saved = @{}
    foreach ($item in Get-ChildItem Env:) {
        if ($item.Name -match '^(CARGO($|_)|RUST(C|FLAGS|DOC)|CFG_|RUSTUP_TOOLCHAIN$|SCCACHE_)') {
            $saved[$item.Name] = $item.Value
        }
    }
    foreach ($name in $buildEnvironment.Keys) {
        if (!$saved.ContainsKey($name)) {
            $saved[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
        }
    }
    Push-Location -LiteralPath $output
    try {
        foreach ($name in $saved.Keys) { Remove-Item -LiteralPath "Env:$name" -ErrorAction SilentlyContinue }
        foreach ($name in $buildEnvironment.Keys) {
            [Environment]::SetEnvironmentVariable($name, $buildEnvironment[$name], 'Process')
        }
        Write-Host ('Bootstrap: {0}' -f $cargo)
        Write-Host ('rustc: {0}' -f $rustc)
        Write-Host ('Arguments: {0}' -f ($arguments -join ' '))
        Invoke-BootstrapOwnedCommand (@($cargo) + $arguments)
        $built = & $artifact --version --verbose
        if ($LASTEXITCODE -ne 0 -or $built -notcontains "commit-hash: $commit" -or
                $built -notcontains "release: $release" -or $built -notcontains "host: $triple") {
            throw "Built Cargo does not match the requested identity: $artifact"
        }
        $built
        Get-FileHash -LiteralPath $artifact -Algorithm SHA256 | Format-List Algorithm, Hash, Path
    } finally {
        foreach ($name in $saved.Keys) {
            if ($null -eq $saved[$name]) {
                Remove-Item -LiteralPath "Env:$name" -ErrorAction SilentlyContinue
            } else {
                [Environment]::SetEnvironmentVariable($name, $saved[$name], 'Process')
            }
        }
        Pop-Location
    }
} finally {
    try {
        if ($null -ne $ownedStage -and !(Test-Path -LiteralPath $inFlight) -and
                !(Test-Path -LiteralPath $cleanupFailed)) {
            Assert-PlainDirectory $ownedStage
            [IO.Directory]::Delete($ownedStage, $true)
        }
    } finally { $lease.Dispose() }
}
