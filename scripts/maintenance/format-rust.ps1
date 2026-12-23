# Keep setup's dated pin. A machine with that same release already installed
# under the rolling name need not download a second copy.
$ErrorActionPreference = 'Stop'
$pin = $args[0]
$options = @($args | Select-Object -Skip 1)
$homePath = rustup show home
if ($LASTEXITCODE) { exit $LASTEXITCODE }
$hostTriple = "$([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture)-pc-windows-msvc"
$hostTriple = $hostTriple.Replace('X64', 'x86_64').Replace('Arm64', 'aarch64')
$tools = Join-Path $homePath 'toolchains'
$selected = $pin
if (!(Test-Path -LiteralPath "$tools\$pin-$hostTriple\bin\rustfmt.exe" -PathType Leaf)) {
    $manifest = "$tools\nightly-$hostTriple\lib\rustlib\multirust-channel-manifest.toml"
    if ((Test-Path -LiteralPath "$tools\nightly-$hostTriple\bin\rustfmt.exe" -PathType Leaf) -and
        (Test-Path -LiteralPath $manifest -PathType Leaf) -and
        (Get-Content -LiteralPath $manifest -TotalCount 3) -ccontains ('date = "' + $pin.Substring(8) + '"')) {
        $selected = 'nightly'
    }
}
rustup run $selected cargo fmt @options
exit $LASTEXITCODE
