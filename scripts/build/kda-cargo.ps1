# Build-tool entrypoint only: does not publish or execute KDA analysis.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
if ($args.Count -lt 1) { throw 'Missing KDA checkout root.' }
$checkout = $args[0]
$forwarded = @($args | Select-Object -Skip 1)
$pythonName = if ([string]::IsNullOrWhiteSpace($env:KDA_BUILD_PYTHON)) { 'python' } else { $env:KDA_BUILD_PYTHON }
$pythonExecutable = if ($pythonName -match '[/\\:]') {
    # A configured path is a file, not a Get-Command wildcard pattern.
    $application = Get-Item -LiteralPath $pythonName -Force -ErrorAction Stop
    if ($application -isnot [IO.FileInfo] -or $application.Extension -ieq '.ps1') {
        throw "KDA_BUILD_PYTHON must name an existing application: $pythonName"
    }
    $application.FullName
} else {
    (Get-Command -Name $pythonName -CommandType Application -ErrorAction Stop | Select-Object -First 1).Source
}
$previousAutomaticInstall = $env:PYTHON_MANAGER_AUTOMATIC_INSTALL
try {
    $env:PYTHON_MANAGER_AUTOMATIC_INSTALL = 'false'
    & $pythonExecutable -I -B (Join-Path $PSScriptRoot 'kda_cargo_build.py') --repo-root $checkout @forwarded
    $code = $LASTEXITCODE
}
finally {
    if ($null -eq $previousAutomaticInstall) {
        Remove-Item Env:PYTHON_MANAGER_AUTOMATIC_INSTALL -ErrorAction SilentlyContinue
    } else {
        $env:PYTHON_MANAGER_AUTOMATIC_INSTALL = $previousAutomaticInstall
    }
}
exit $code
