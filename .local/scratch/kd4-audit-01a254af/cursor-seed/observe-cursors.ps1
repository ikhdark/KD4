param([Parameter(Mandatory=$true)][string]$Codex)
$ErrorActionPreference = 'Stop'
$work = (Get-Location).Path
$private = Join-Path $work ('cursor-home-' + [guid]::NewGuid().ToString('N'))
$sessions = Join-Path $private 'sessions\2026\10\30'
[void][IO.Directory]::CreateDirectory($sessions)
$utf8 = [Text.UTF8Encoding]::new($false)
for ($n = 1; $n -le 3; $n++) {
    $id = '00000000-0000-4000-8000-{0:D12}' -f $n
    $stamp = '2026-10-30T00:00:0{0}Z' -f $n
    $disk = '2026-10-30T00-00-0{0}' -f $n
    $rows = @(
        @{timestamp=$stamp;type='session_meta';payload=@{id=$id;timestamp=$stamp;cwd=$work;originator='kdr_cursor_observation';cli_version='0.0.0';source='cli';model_provider='openai'}},
        @{timestamp=$stamp;type='event_msg';payload=@{type='user_message';message="Cursor observation row $n";images=@();local_images=@();text_elements=@()}}
    )
    [IO.File]::WriteAllLines((Join-Path $sessions "rollout-$disk-$id.jsonl"), [string[]]($rows | ForEach-Object { ConvertTo-Json -InputObject $_ -Compress -Depth 12 }), $utf8)
}
$si = [Diagnostics.ProcessStartInfo]::new($Codex,'app-server --listen stdio://')
$si.UseShellExecute = $false
$si.RedirectStandardInput = $true
$si.RedirectStandardOutput = $true
$si.RedirectStandardError = $true
$si.WorkingDirectory = $work
$si.EnvironmentVariables['CODEX_HOME'] = $private
$si.EnvironmentVariables['CODEX_SQLITE_HOME'] = $private
$p = [Diagnostics.Process]::Start($si)
$err = $p.StandardError.ReadToEndAsync()
$deadline = [DateTime]::UtcNow.AddSeconds(24)
$script:nextId = 0
function Invoke-CursorRpc($method, $params) {
    $id = ++$script:nextId
    $p.StandardInput.WriteLine((ConvertTo-Json -InputObject @{id=$id;method=$method;params=$params} -Depth 12 -Compress))
    $p.StandardInput.Flush()
    do {
        $ms = [int]($deadline - [DateTime]::UtcNow).TotalMilliseconds
        if ($ms -le 0) { throw 'Private app-server RPC deadline' }
        $read = $p.StandardOutput.ReadLineAsync()
        if (!$read.Wait($ms)) { throw "Private app-server response deadline: $method" }
        if ($null -eq $read.Result) { throw "Private app-server closed stdout: $method" }
        $row = ConvertFrom-Json $read.Result
    } until ($row.id -eq $id)
    $row
}
function Write-CursorObservation($label, $request, $response) {
    ConvertTo-Json -InputObject @{label=$label;request=$request;ids=@($response.result.data | ForEach-Object { $_.id });next=$response.result.nextCursor;back=$response.result.backwardsCursor;error=$response.error} -Depth 12 -Compress
}
try {
    $init = Invoke-CursorRpc 'initialize' @{clientInfo=@{name='kdr-cursor-observation';version='1'};capabilities=@{experimentalApi=$true}}
    if ($init.error) { throw (ConvertTo-Json -InputObject $init.error -Compress) }
    $p.StandardInput.WriteLine('{"method":"initialized","params":{}}')
    foreach ($direction in 'asc','desc') {
        $params = @{limit=1;sortKey='created_at';sortDirection=$direction;useStateDbOnly=$false;sourceKinds=@('cli')}
        $first = Invoke-CursorRpc 'thread/list' $params
        Write-CursorObservation "$direction-first" $params $first
        if (!$first.result.nextCursor) { continue }
        $params.cursor = $first.result.nextCursor
        $page = Invoke-CursorRpc 'thread/list' $params
        Write-CursorObservation "$direction-forward" $params $page
        if (!$page.result.backwardsCursor) { continue }
        $params.sortDirection = if ($direction -eq 'asc') { 'desc' } else { 'asc' }
        $params.cursor = $page.result.backwardsCursor
        Write-CursorObservation "$direction-backward" $params (Invoke-CursorRpc 'thread/list' $params)
        $params.cursor = $params.cursor.Replace('created-at-v2|','')
        Write-CursorObservation "$direction-legacy" $params (Invoke-CursorRpc 'thread/list' $params)
    }
} finally {
    $p.StandardInput.Close()
    if (!$p.WaitForExit(4500)) { $p.Kill(); [void]$p.WaitForExit(2000); Write-Output 'private app-server required cleanup' }
    if ($err.IsCompleted -and $p.ExitCode -ne 0) { [Console]::Error.WriteLine($err.Result) }
    Write-Output "private app-server pid=$($p.Id) exit=$($p.ExitCode)"
    $p.Dispose()
}
