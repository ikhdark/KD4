param([Parameter(Mandatory=$true)][string]$Codex)
$ErrorActionPreference = 'Stop'
$work = (Get-Location).Path
$private = Join-Path $work ('cursor-home-' + [guid]::NewGuid().ToString('N'))
$sessions = Join-Path $private 'sessions\2026\10\30'
[void][IO.Directory]::CreateDirectory($sessions)
$utf8 = [Text.UTF8Encoding]::new($false)

$files = @{}
$ids = @{}
$fragment = '{"format_version":2,"type":"response_item","typed":{"reasoning":{"summary":['
$valid = '{"format_version":2,"type":"response_item","typed":{"reasoning":{"summary":[]}},"timestamp":"2026-10-30T00:00:04Z"}'
$unknown = '{"format_version":2,"type":"response_item","typed":{"unknown_variant":{}},"timestamp":"2026-10-30T00:00:04Z"}'
for ($n = 1; $n -le 3; $n++) {
    $id = '00000000-0000-4000-8000-{0:D12}' -f $n
    $ids[$n] = $id
    $stamp = '2026-10-30T00:00:0{0}Z' -f $n
    $disk = '2026-10-30T00-00-0{0}' -f $n
    $first = ConvertTo-Json -InputObject ([ordered]@{format_version=2;type='session_meta';timestamp=$stamp;payload=@{session_id=$id;id=$id;timestamp=$stamp;cwd=$work;originator='kdr_rollout_observation';cli_version='0.0.0';source='cli';model_provider='openai'}}) -Compress -Depth 12
    $front = ConvertTo-Json -InputObject ([ordered]@{timestamp=$stamp;type='event_msg';payload=@{type='user_message';message="Rollout observation row $n";images=@();local_images=@();text_elements=@()}}) -Compress -Depth 12
    $path = Join-Path $sessions "rollout-$disk-$id.jsonl"
    $files[$n] = $path
    $body = switch ($n) {
        1 { $first + "`n" + $front + "`n" }
        2 { $first + "`n" + $front + "`n" + $unknown + "`n" }
        3 { $first + "`n" + $front + "`n" + $valid + "`n" }
    }
    [IO.File]::WriteAllText($path, $body, $utf8)
}
function Invoke-CursorRpc($method, $params) {
    $id = ++$script:nextId
    $script:p.StandardInput.WriteLine((ConvertTo-Json -InputObject @{id=$id;method=$method;params=$params} -Depth 12 -Compress))
    $script:p.StandardInput.Flush()
    do {
        $ms = [int]($script:deadline - [DateTime]::UtcNow).TotalMilliseconds
        if ($ms -le 0) { throw 'Private app-server RPC deadline' }
        $read = $script:p.StandardOutput.ReadLineAsync()
        if (!$read.Wait($ms)) { throw "Private app-server response deadline: $method" }
        if ($null -eq $read.Result) { throw "Private app-server closed stdout: $method" }
        $row = ConvertFrom-Json $read.Result
    } until ($row.id -eq $id)
    $row
}

function Start-Capture {
$si = [Diagnostics.ProcessStartInfo]::new($Codex,'app-server --listen stdio://')
$si.UseShellExecute = $false
$si.RedirectStandardInput = $true
$si.RedirectStandardOutput = $true
$si.RedirectStandardError = $true
$si.WorkingDirectory = $work
$si.EnvironmentVariables['CODEX_HOME'] = $private
$si.EnvironmentVariables['CODEX_SQLITE_HOME'] = $private
$script:p = [Diagnostics.Process]::Start($si)
$script:err = $script:p.StandardError.ReadToEndAsync()
$script:deadline = [DateTime]::UtcNow.AddSeconds(16)
$script:nextId = 0

    $init = Invoke-CursorRpc 'initialize' @{clientInfo=@{name='kdr-rollout-observation';version='1'};capabilities=@{experimentalApi=$true}}
    if ($init.error) { throw (ConvertTo-Json -InputObject $init.error -Compress) }
    $script:p.StandardInput.WriteLine('{"method":"initialized","params":{}}')
}
function Stop-Capture {
    if ($null -eq $script:p) { return }
    $script:p.StandardInput.Close()
    if (!$script:p.WaitForExit(3500)) { $script:p.Kill(); [void]$script:p.WaitForExit(2000); Write-Output 'private app-server required cleanup' }
    if ($script:err.IsCompleted) {
        $diagnostics = $script:err.Result.Split([char]10) | Where-Object { $_ -match 'incomplete typed rollout|known gap|gap reconstruction' }
        foreach ($entry in $diagnostics) { Write-Output $entry }
    }
    Write-Output "private app-server pid=$($script:p.Id) exit=$($script:p.ExitCode)"
    $script:p.Dispose()
    $script:p = $null
}
function Note-Resume($label, $index) {
    $r = Invoke-CursorRpc 'thread/resume' @{threadId=$ids[$index];path=$files[$index];excludeTurns=$false;persistExtendedHistory=$false}
    ConvertTo-Json -InputObject @{label=$label;seed=$files[$index];path=$r.result.thread.path;thread=$r.result.thread.id;git=$r.result.thread.gitInfo;error=$r.error;turnCount=@($r.result.thread.turns | Where-Object { $null -ne $_ }).Count} -Depth 12 -Compress
}
function Note-Read($label, $thread) {
    $r = Invoke-CursorRpc 'thread/read' @{threadId=$thread;includeTurns=$true}
    ConvertTo-Json -InputObject @{label=$label;thread=$r.result.thread.id;git=$r.result.thread.gitInfo;error=$r.error;turnCount=@($r.result.thread.turns | Where-Object { $null -ne $_ }).Count} -Depth 12 -Compress
}
try {
    Start-Capture
    $base = Invoke-CursorRpc 'thread/metadata/update' @{threadId=$ids[1];gitInfo=@{branch='kdr-clean-index-prime'}}
    ConvertTo-Json -InputObject @{label='clean-index-prime';thread=$base.result.thread.id;error=$base.error} -Depth 12 -Compress
    Stop-Capture
    [IO.File]::AppendAllText($files[1],$fragment,$utf8)
    Start-Capture
    Note-Resume 'clean-v2-control' 3
    Note-Resume 'unknown-frame-control' 2
    Note-Resume 'before-append' 1
    $r = Invoke-CursorRpc 'thread/metadata/update' @{threadId=$ids[1];gitInfo=@{branch='kdr-observed-after-torn'}}
    ConvertTo-Json -InputObject @{label='native-append';thread=$r.result.thread.id;error=$r.error} -Depth 12 -Compress
    $bytes=[IO.File]::ReadAllText($files[1])
    ConvertTo-Json -InputObject @{label='physical-after';byteLength=([IO.FileInfo]::new($files[1]).Length);fragmentRetained=$bytes.Contains($fragment);laterRecordPresent=$bytes.Contains('kdr-observed-after-torn')} -Compress
    Note-Read 'after-append' $ids[1]
    Stop-Capture
    Start-Capture
    Note-Resume 'after-restart-one' 1
    Stop-Capture
    Start-Capture
    Note-Resume 'after-restart-two' 1
} finally { Stop-Capture }
