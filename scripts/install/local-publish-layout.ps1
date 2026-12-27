# Local runtime layouts and the executable paths affected by a directory swap.
# Flat Cargo builds pin codex-rg.exe at compile time. Package builds need a
# real bin/ sibling of codex-path/ under their own codex-package.json root.
$script:PublishPackageRoles = @{
    "entrypoint" = "bin/codex.exe"
    "code-mode-host" = "bin/codex-code-mode-host.exe"
    "ripgrep" = "codex-path/rg.exe"
}

function Get-LocalPublishLayout {
    param([string]$InstallDir, [switch]$Package)

    if ($Package) {
        $root = Join-Path $InstallDir "kd4-package"
        $codex = Join-Path $root $script:PublishPackageRoles["entrypoint"]
        $codeModeHost = Join-Path $root $script:PublishPackageRoles["code-mode-host"]
        $ripgrep = Join-Path $root $script:PublishPackageRoles["ripgrep"]
    }
    else {
        $root = $InstallDir
        $codex = Join-Path $root "codex.exe"
        $codeModeHost = Join-Path $root "codex-code-mode-host.exe"
        $ripgrep = Join-Path $root "codex-rg.exe"
    }
    return [pscustomobject]@{
        Root = $root
        Codex = $codex
        CodeModeHost = $codeModeHost
        Ripgrep = $ripgrep
        Receipt = Join-Path (Split-Path -Parent $codex) "build-receipt.json"
        Manifest = if ($Package) { Join-Path $root "codex-package.json" }
    }
}

function Get-LocalPublishProcessPaths {
    param([string]$InstallDir)

    # Either layout can be carried forward by a swap of the outer directory.
    foreach ($package in @($false, $true)) {
        $layout = Get-LocalPublishLayout -InstallDir $InstallDir -Package:$package
        $layout.Codex
        $layout.CodeModeHost
        $layout.Ripgrep
    }
    # Protect legacy children too, without installing those helpers anew.
    Join-Path $InstallDir "codex-resources\codex-windows-sandbox-setup.exe"
    Join-Path $InstallDir "codex-resources\codex-command-runner.exe"
}

function Assert-LocalPublishLayout {
    param([string]$InstallDir, [object]$Layout)

    # A no-op must not bless redirected bytes that the native loader rejects.
    $paths = @($InstallDir, $Layout.Codex, $Layout.CodeModeHost, $Layout.Ripgrep)
    if ($Layout.Manifest) {
        $paths += @($Layout.Root, $Layout.Manifest, (Split-Path -Parent $Layout.Codex),
            (Split-Path -Parent $Layout.Ripgrep), $Layout.Receipt)
    }
    foreach ($path in $paths) {
        $item = Get-Item -LiteralPath $path -Force -ErrorAction SilentlyContinue
        if ($null -ne $item -and ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "Cannot publish through a runtime reparse point: $path"
        }
    }
    if (-not $Layout.Manifest -or -not (Test-Path -LiteralPath $Layout.Root)) { return }

    # Do not commandeer a user's directory or expose carry-forward executables
    # in the package's trusted command directory.
    if (-not (Test-Path -LiteralPath $Layout.Manifest -PathType Leaf) -and
        @(Get-ChildItem -LiteralPath $Layout.Root -Force).Count -gt 0) {
        throw "Refusing to replace a nonempty directory without package metadata: $($Layout.Root)"
    }
    $pathDir = Split-Path -Parent $Layout.Ripgrep
    if (Test-Path -LiteralPath $pathDir) {
        foreach ($item in Get-ChildItem -LiteralPath $pathDir -Force) {
            if ($item.PSIsContainer -or $item.FullName -ine $Layout.Ripgrep) {
                throw "Unexpected file in the package command directory: $($item.FullName)"
            }
        }
    }
}
