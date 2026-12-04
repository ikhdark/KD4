param(
    [string] $Toolchain = 'stable',
    [string] $RuntimePath = (Join-Path (Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $PSScriptRoot))) 'allocative')
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false

$derive = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../..')).Path
$thirdParty = Split-Path -Parent $derive
$vendor = ((Resolve-Path -LiteralPath (Join-Path $thirdParty 'cargo-vendor')).Path).Replace('\', '/')
$runtime = (Resolve-Path -LiteralPath $RuntimePath).Path
$scratch = Join-Path ([System.IO.Path]::GetTempPath()) ('kd4-allocative-tests-' + [guid]::NewGuid())
$oldCargoHome = $env:CARGO_HOME
$oldTargetDir = $env:CARGO_TARGET_DIR
function Invoke-Cargo {
    & cargo "+$Toolchain" @args
    if ($LASTEXITCODE -ne 0) { throw "cargo $args exited with $LASTEXITCODE" }
}

New-Item -ItemType Directory -Path $scratch | Out-Null
try {
    $env:CARGO_HOME = Join-Path $scratch 'cargo'
    $env:CARGO_TARGET_DIR = Join-Path $scratch 'target'
    foreach ($name in 'cargo', 'runtime', 'derive', 'native', 'renamed', 'diagnostics') {
        New-Item -ItemType Directory -Path (Join-Path $scratch $name) | Out-Null
    }

    $deriveTomlPath = (Join-Path $scratch 'derive').Replace('\', '/')
    @"
[source.crates-io]
replace-with = "local-mirror"
[source.local-mirror]
directory = "$vendor"
[patch.crates-io]
allocative_derive = { path = "$deriveTomlPath" }
"@ | Set-Content -Encoding utf8 -LiteralPath (Join-Path $env:CARGO_HOME 'config.toml')

    foreach ($entry in @(@($runtime, 'runtime'), @($derive, 'derive'))) {
        $destination = Join-Path $scratch $entry[1]
        foreach ($member in 'Cargo.toml', 'src', 'build.rs') {
            $source = Join-Path $entry[0] $member
            if (Test-Path -LiteralPath $source) {
                Copy-Item -LiteralPath $source -Destination $destination -Recurse
            }
        }
    }

    foreach ($name in 'native', 'renamed', 'diagnostics') {
        $package = Join-Path $scratch $name
        $dep = if ($name -eq 'renamed') { 'memory_profile' } else { 'allocative' }
        @"
[package]
name = "allocative_${name}_fixture"
version = "0.0.0"
edition = "2024"
[dependencies]
$dep = { package = "allocative", path = "../runtime" }
[lib]
path = "lib.rs"
"@ | Set-Content -Encoding utf8 -LiteralPath (Join-Path $package 'Cargo.toml')
        Copy-Item -LiteralPath (Join-Path $PSScriptRoot "$name.rs") -Destination (Join-Path $package 'lib.rs')
    }

    Push-Location -LiteralPath $scratch
    try {
        Invoke-Cargo test --offline --manifest-path native/Cargo.toml
        Invoke-Cargo test --offline --manifest-path renamed/Cargo.toml

        $log = & cargo "+$Toolchain" check --offline --manifest-path diagnostics/Cargo.toml 2>&1 | Out-String
        if ($LASTEXITCODE -eq 0) { throw 'Invalid macro placements unexpectedly compiled' }
        foreach ($expectation in @(
            @('visit` is only supported on fields', 2),
            @('bound` is only supported on types', 3),
            @('root does not accept arguments', 1)
        )) {
            if (([regex]::Matches($log, [regex]::Escape($expectation[0]))).Count -ne $expectation[1]) {
                throw "Expected $($expectation[1]) diagnostics for $($expectation[0]):`n$log"
            }
        }
        Write-Output 'Verified six intentional macro diagnostics'
    } finally {
        Pop-Location
    }
} finally {
    $env:CARGO_HOME = $oldCargoHome
    $env:CARGO_TARGET_DIR = $oldTargetDir
    if (Test-Path -LiteralPath $scratch) {
        Remove-Item -LiteralPath $scratch -Recurse -Force
    }
}
