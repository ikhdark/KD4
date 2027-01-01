Remove-Item Env:CODEX_INTERNAL_POWERSHELL_PARSER_SOURCE -ErrorAction SilentlyContinue

# Snapshot stock semantic variables before parser-local bindings are introduced.
$script:kd4ReservedBindingNames = @{}
foreach ($variable in @(Microsoft.PowerShell.Utility\Get-Variable)) {
    $script:kd4ReservedBindingNames[$variable.Name.ToLowerInvariant()] = $true
}
foreach ($name in @('lastexitcode', 'matches', 'foreach', 'switch', 'psitem', '_')) {
    $script:kd4ReservedBindingNames[$name] = $true
}

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

# Long-lived PowerShell AST parser used by the Rust command-safety layer on Windows.
# The caller starts one child process per trusted PowerShell language flavor and then sends
# newline-delimited JSON requests over stdin (256 KiB UTF-8 maximum, excluding LF):
#   { "id": <u64>, "operation": "syntax", "payload": "<base64 UTF-16LE script>" }
#   { "id": <u64>, "operation": "resolve", "command_name": "git",
#     "native_argument_mode": "Standard", "powershell_version": "7.5.2",
#     "resolution": { "cwd": "...", "path": "...", "pathext": "..." } }
# Syntax replies describe AST evidence, never executable lookup:
#   { "id": <same>, "status": "ok", "commands": [["git", "status"]],
#     "statements": [{ "commands": 1, "leaves": "no", "keeps_exit": false }],
#     "last_pipeline": { "commands": [["git", "status"]], "silenced": [] },
#     "standalone_command": true, "direct_argv": ["git", "status"],
#     "inspection_argv": ["git", "status"], "native_argument_mode": "Standard",
#     "powershell_version": "7.5.2" }
#   { "id": <same>, "status": "unsupported", "commands": [["pytest", "$folder"]],
#     "statements": [{ "commands": 1, "leaves": "last_code", "keeps_exit": true }],
#     "last_pipeline": { "commands": [], "silenced": ["copy-item"] } }
#   { "id": <same>, "status": "parse_failed" | "parse_errors",
#     "syntax_error": "bounded parser diagnostics, only for parse_errors" }
# Resolution replies contain only the current application result (or null):
#   { "id": <same>, "status": "resolved", "resolved_application": "C:\\Git\\bin\\git.exe" }
# Unsupported or failed analysis cannot be used to prove direct execution.

# Use BOM-free UTF-8 and one LF terminator. The solely authorized writer of
# stdin is the Rust parent, which enforces the protocol cap before writing.
$utf8 = [System.Text.UTF8Encoding]::new($false)
$maxFrameBytes = 256 * 1024
$stdin = [System.IO.StreamReader]::new([Console]::OpenStandardInput(), $utf8, $false)
$stdout = [System.IO.StreamWriter]::new([Console]::OpenStandardOutput(), $utf8)
$stdout.NewLine = "`n"
$stdout.AutoFlush = $true

function New-ParseFailureResponse {
    param($RequestId)
    return @{ id = $RequestId; status = 'parse_failed' }
}

# A lookup key does not authorize a write: Test-OrdinaryLocalBinding also
# excludes automatic and preference variables across the entire input AST.
function Get-LocalVariableKey {
    param($variable)
    if ($variable -isnot [System.Management.Automation.Language.VariableExpressionAst] -or
        $variable.Splatted -or -not $variable.VariablePath.IsUnscopedVariable) { return $null }
    $name = $variable.VariablePath.UserPath
    if ([string]::IsNullOrEmpty($name) -or $name.Contains(':')) { return $null }
    return $name.ToLowerInvariant()
}

function Test-OrdinaryLocalBinding {
    param($variable)
    if ($variable -isnot [System.Management.Automation.Language.VariableExpressionAst] -or
        $variable.Splatted -or -not $variable.VariablePath.IsUnscopedVariable) { return $false }
    $name = $variable.VariablePath.UserPath
    if ([string]::IsNullOrEmpty($name) -or $name -notmatch '^[A-Za-z_][A-Za-z0-9_]*$') { return $false }
    $key = $name.ToLowerInvariant()
    return -not $key.StartsWith('ps') -and -not $key.EndsWith('preference') -and
        -not $script:kd4ReservedBindingNames.ContainsKey($key)
}

function Invoke-ParseRequest {
    param($RequestId, $Source)

    $tokens = $null
    $errors = $null

    $ast = $null
    try {
        $ast = [System.Management.Automation.Language.Parser]::ParseInput(
            $Source,
            [ref]$tokens,
            [ref]$errors
        )
    } catch {
        return (New-ParseFailureResponse $RequestId)
    }

    if ($errors.Count -gt 0) {
        # Return diagnostics from this parse, not a second parser process or an
        # execution attempt. Bound both count and text; never echo the source.
        $diagnostics = @(foreach ($error in ($errors | Select-Object -First 3)) {
            $message = ([string]$error.Message).Replace("`r", ' ').Replace("`n", ' ')
            if ($message.Length -gt 240) {
                $message = $message.Substring(0, 240) + '…'
            }
            'line {0}, column {1} ({2}): {3}' -f $error.Extent.StartLineNumber,
                $error.Extent.StartColumnNumber, $error.ErrorId, $message
        })
        if ($errors.Count -gt 3) {
            $diagnostics += '{0} further parser errors omitted.' -f ($errors.Count - 3)
        }
        return @{ id = $RequestId; status = 'parse_errors'; syntax_error = ($diagnostics -join "`n") }
    }

    # Top-level AST regions and collections outside the end-block statement list
    # can execute code that the command lowering below does not inspect.
    $cleanBlock = $ast.PSObject.Properties['CleanBlock']
    if (
        $ast.ParamBlock -ne $null -or
        $ast.DynamicParamBlock -ne $null -or
        $ast.BeginBlock -ne $null -or
        $ast.ProcessBlock -ne $null -or
        ($cleanBlock -ne $null -and $cleanBlock.Value -ne $null) -or
        $ast.UsingStatements.Count -gt 0 -or
        $ast.EndBlock.Traps.Count -gt 0
    ) {
        return (New-UnsupportedResponse $RequestId $ast)
    }

    # PowerShell's stop-parsing marker hands the remaining source text to native
    # commands with runtime argument handling that does not match the AST shape we
    # flatten below. Keep that form out of the argv-like lowering path entirely.
    foreach ($token in $tokens) {
        if ($token.Text -eq '--%') {
            return (New-UnsupportedResponse $RequestId $ast)
        }
    }

    # Only accept AST shapes we can flatten into a list of argv-like command words.
    # Preference/automatic/scoped writes can change later command arguments
    # without an explicit variable-writing parameter on the intervening command.
    foreach ($write in $ast.FindAll({
        param($node)
        $node -is [System.Management.Automation.Language.AssignmentStatementAst] -or
        $node -is [System.Management.Automation.Language.ForEachStatementAst]
    }, $true)) {
        $target = if ($write -is [System.Management.Automation.Language.ForEachStatementAst]) {
            $write.Variable
        } else { $write.Left }
        if (-not (Test-OrdinaryLocalBinding $target)) {
            return (New-UnsupportedResponse $RequestId $ast)
        }
    }
    # Anything more dynamic than that becomes "unsupported" instead of being guessed at.
    $commands = [System.Collections.ArrayList]::new()
    $counts = [System.Collections.Generic.List[int]]::new()
    $localConstants = @{}
    $commandOutputVariables = @{}

    foreach ($statement in $ast.EndBlock.Statements) {
        # The number of commands after each statement; the last one is added below.
        if ($statement -ne $ast.EndBlock.Statements[0]) { $counts.Add($commands.Count) }
        # Exit-code propagation is process-local control flow, not a write.
        # Inspect the complete AST extent; no arbitrary condition or body is
        # discarded just because it starts with "if" or "exit".
        if (Test-NativeExitGuard $statement) {
            continue
        }
        if ($statement -is [System.Management.Automation.Language.IfStatementAst]) {
            if (Add-CommandsFromIfStatement $statement $commands $localConstants) {
                continue
            }
            $commands = $null
            break
        }
        if ($statement -is [System.Management.Automation.Language.AssignmentStatementAst]) {
            if ($statement.Operator -ne [System.Management.Automation.Language.TokenKind]::Equals) {
                return (New-UnsupportedResponse $RequestId $ast)
            }
            if (Add-LocalScalarConstant $statement $localConstants) {
                $name = $statement.Left.VariablePath.UserPath.ToLowerInvariant()
                $null = $commandOutputVariables.Remove($name)
                continue
            }

            if (Add-CommandOutputAssignment $statement $commands $localConstants $commandOutputVariables) {
                continue
            }

            if (Test-PureLocalStatement $statement) {
                $localConstants.Clear()
                $commandOutputVariables.Clear()
                continue
            }

            $commands = $null
            break
        }

        if (Test-IsBareCommandOutputRead $statement $commandOutputVariables) {
            continue
        }

        if (Test-PureLocalStatement $statement) {
            # Loops may overwrite an earlier literal binding. Do not use a
            # pre-loop value as proof of later command arguments.
            $localConstants.Clear()
            $commandOutputVariables.Clear()
            continue
        }

        if (-not (Add-CommandsFromPipelineBase $statement $commands $localConstants)) {
            if (Test-DataOutputLoop $statement) {
                # This bounded AST proof describes output, not literal argv or
                # iteration count. Keep the command visible to policy consumers.
                $null = $commands.Add(@('Write-Output'))
                $localConstants.Clear()
                $commandOutputVariables.Clear()
                continue
            }
            $commands = $null
            break
        }
    }

    if ($commands -ne $null) {
        $normalized = [System.Collections.ArrayList]::new()
        foreach ($cmd in $commands) {
            # Convert every successful parse result to an array-of-arrays shape so the Rust
            # side can deserialize one uniform representation.
            if ($cmd -is [string]) {
                $null = $normalized.Add(@($cmd))
                continue
            }

            if ($cmd -is [System.Array] -or $cmd -is [System.Collections.IEnumerable]) {
                $null = $normalized.Add(@($cmd))
                continue
            }

            $normalized = $null
            break
        }

        $commands = $normalized
    }

    if ($commands -eq $null) {
        return (New-UnsupportedResponse $RequestId $ast)
    }
    $counts.Add($commands.Count)

    $standaloneCommand = Get-StandaloneCommand $ast
    $directArgv = Get-DirectArgvCandidate $standaloneCommand
    $inspectionArgv = $directArgv
    if ($inspectionArgv -eq $null) {
        $inspectionArgv = Get-DirectArgvCandidate $standaloneCommand $true
    }
    $nativeArgumentMode = $null
    $powershellVersion = $null
    if ($directArgv -ne $null -or $inspectionArgv -ne $null) {
        # PowerShell's Legacy argument mode reconstructs one native command line.
        # That is not unambiguously equivalent to passing an argv vector, especially for empty
        # and quoted arguments. Standard and Windows mode both use the modern argv contract for
        # .exe applications; the Rust side separately proves that the resolved target is an .exe.
        $modeVariable = Get-Variable -Name PSNativeCommandArgumentPassing -ErrorAction SilentlyContinue
        if ($modeVariable -ne $null) {
            $mode = $modeVariable.Value.ToString()
            if ($mode -eq 'Standard' -or $mode -eq 'Windows') {
                $nativeArgumentMode = $mode
                $powershellVersion = $PSVersionTable.PSVersion.ToString()
            }
        }

        if ($nativeArgumentMode -eq $null) {
            $directArgv = $null
            $inspectionArgv = $null
        }
    }

    return @{
        id = $RequestId
        status = 'ok'
        commands = $commands
        statements = @(Get-StatementEnds $ast.EndBlock.Statements $counts @{})
        last_pipeline = @{ commands = Get-LastPipeline $ast; silenced = Get-SilencedCommands $ast }
        standalone_command = $standaloneCommand -ne $null
        direct_argv = $directArgv
        inspection_argv = $inspectionArgv
        native_argument_mode = $nativeArgumentMode
        powershell_version = $powershellVersion
    }
}

# What can decide the exit code of the script: the statements that start commands, that can end
# the script, or that succeed by themselves. Of the last kind, the first in a row is enough.
# $counts holds the number of listed commands after each statement, and $functions the names of
# the functions that the script defines.
function Get-StatementEnds {
    param($statements, $counts, $functions)

    $before = 0
    $succeeded = $false
    for ($index = 0; $index -lt $statements.Count; $index++) {
        $statement = $statements[$index]
        $exit = $statement.Find({
            param($node)
            $node -is [System.Management.Automation.Language.ExitStatementAst] -or
            $node -is [System.Management.Automation.Language.ThrowStatementAst]
        }, $true)
        $leaves = if ($null -eq $exit) { 'no' }
            elseif ($statement.Extent.Text -match '\$LASTEXITCODE|\$\?') { 'last_code' }
            else { 'chosen' }
        # It may skip its body, or its commands are listed with the function that it calls.
        $keepsExit = $statement -is [System.Management.Automation.Language.LoopStatementAst] -or
            $statement -is [System.Management.Automation.Language.SwitchStatementAst] -or
            $statement -is [System.Management.Automation.Language.FunctionDefinitionAst] -or
            ($statement -is [System.Management.Automation.Language.IfStatementAst] -and
                $null -eq $statement.ElseClause) -or
            $null -ne $statement.Find({
                param($node)
                $node -is [System.Management.Automation.Language.CommandAst] -and
                $functions.ContainsKey([string]$node.GetCommandName())
            }, $true)
        $startsNothing = $leaves -eq 'no' -and $counts[$index] -eq $before
        if (-not $startsNothing -or -not ($keepsExit -or $succeeded)) {
            @{ commands = $counts[$index]; leaves = $leaves; keeps_exit = $keepsExit }
        }
        $succeeded = $startsNothing -and ($succeeded -or -not $keepsExit)
        $before = $counts[$index]
    }
}

# What a script that is no list of literal commands starts, for recognition only. No value is
# evaluated: a word that PowerShell would compute stands in its source form.
function New-UnsupportedResponse {
    param($requestId, $ast)

    $nodes = @($ast.FindAll({
        param($node)
        $node -is [System.Management.Automation.Language.CommandBaseAst] -or
        $node -is [System.Management.Automation.Language.AssignmentStatementAst] -or
        $node -is [System.Management.Automation.Language.ForEachStatementAst] -or
        $node -is [System.Management.Automation.Language.FunctionDefinitionAst]
    }, $true))
    # A variable that is written once, with a constant, reads the same everywhere.
    $constants = @{}
    $written = @{}
    $functions = @{}
    foreach ($node in $nodes) {
        if ($node -is [System.Management.Automation.Language.CommandBaseAst]) { continue }
        if ($node -is [System.Management.Automation.Language.FunctionDefinitionAst]) {
            $functions[$node.Name] = $true
            continue
        }
        $isAssignment = $node -is [System.Management.Automation.Language.AssignmentStatementAst]
        $key = Get-LocalVariableKey $(if ($isAssignment) { $node.Left } else { $node.Variable })
        if ($null -eq $key) { continue }
        if ($written.ContainsKey($key)) {
            $constants.Remove($key)
        } elseif ($isAssignment -and $node.Operator -eq [System.Management.Automation.Language.TokenKind]::Equals) {
            $null = Add-LocalScalarConstant $node $constants
        }
        $written[$key] = $true
    }

    $statements = @(foreach ($block in @($ast.BeginBlock, $ast.ProcessBlock, $ast.EndBlock)) {
        if ($null -ne $block) { $block.Statements }
    })
    $counts = [System.Collections.Generic.List[int]]::new()
    $commands = [System.Collections.Generic.List[object]]::new()
    foreach ($node in $nodes) {
        while ($counts.Count -lt $statements.Count -and
            $node.Extent.StartOffset -ge $statements[$counts.Count].Extent.EndOffset) {
            $counts.Add($commands.Count)
        }
        if ($node -is [System.Management.Automation.Language.CommandAst]) {
            # A function of the script, or a block that is called at once, is listed with
            # its own commands.
            $elements = $node.CommandElements
            if ($elements[0] -is [System.Management.Automation.Language.ScriptBlockExpressionAst] -or
                $functions.ContainsKey([string]$node.GetCommandName())) { continue }
            $words = @()
        } elseif ($node -is [System.Management.Automation.Language.CommandExpressionAst] -and
            $node.Parent -is [System.Management.Automation.Language.PipelineAst] -and
            ($node.Parent.PipelineElements.Count -gt 1 -or $node.Redirections.Count -gt 0)) {
            $elements = @($node.Expression)
            $words = @('Write-Output')
        } else { continue }
        foreach ($element in $elements) { $words += @(ConvertTo-RecognizedWord $element $constants) }
        if ([string]::IsNullOrEmpty($words[0])) { continue }
        $commands.Add([string[]]$words)
        # What goes into a file by a redirection is written as Out-File writes it.
        foreach ($redirection in $node.Redirections) {
            if ($redirection -isnot [System.Management.Automation.Language.FileRedirectionAst] -or
                $redirection.FromStream -notin 'Output', 'All') { continue }
            $words = @('Out-File') + @(ConvertTo-RecognizedWord $redirection.Location $constants)
            if ($redirection.Append) { $words += '-Append' }
            $commands.Add([string[]]$words)
        }
    }
    while ($counts.Count -lt $statements.Count) { $counts.Add($commands.Count) }
    return @{
        id = $requestId
        status = 'unsupported'
        commands = $commands.ToArray()
        statements = @(Get-StatementEnds $statements $counts $functions)
        last_pipeline = @{ commands = Get-LastPipeline $ast; silenced = Get-SilencedCommands $ast }
    }
}

# The commands of the last pipeline, or an empty list unless the script always reaches it, its
# commands alone decide the exit code, and none of them hides its errors. A computed word is null.
# A folder that could not be entered must not stay unnoticed either: the search would run elsewhere.
# What the other commands do is not judged here, but a program that a method starts is no command.
# What cannot be told from the text counts against it: a name that is computed, or one whose
# meaning the script can change.
$endsOrSilences = @(
    '--%', 'RIPGREP_CONFIG_PATH', 'PSDefaultParameterValues', 'ErrorActionPreference', 'SetEnvironmentVariable',
    'SetShouldExit', 'FailFast', 'SetError\b', '::\s*Error\b', '\b(?:Exit|Start|Run|Exec|Create|Invoke|InvokeScript)\s*\(',
    '\$PID\b', '\b(?:alias|function|variable):'
) -join '|'
$loudPreference = '(?m)\$(?:global:|script:)?ErrorActionPreference\s*=\s*([''"]?)(?:Stop|Continue)\1(?=\s*(?:;|$))'
$redefines = @(
    'iex', 'invoke-expression', 'set-alias', 'sal', 'new-alias', 'nal', 'import-alias', 'ipal',
    'import-module', 'ipmo', 'set-variable', 'sv', 'new-variable', 'nv'
)
$entersFolder = @('cd', 'chdir', 'set-location', 'sl', 'push-location', 'pushd', 'pop-location', 'popd')

function Test-SilencesErrors {
    param($command)
    foreach ($redirection in $command.Redirections) {
        if ($redirection.FromStream -in 'Error', 'All') { return $true }
    }
    $elements = @($command.CommandElements)
    for ($index = 0; $index -lt $elements.Count; $index++) {
        $part = $elements[$index]
        if ($part -is [System.Management.Automation.Language.VariableExpressionAst] -and $part.Splatted) { return $true }
        if ($part -isnot [System.Management.Automation.Language.CommandParameterAst] -or
            $part.ParameterName -notmatch '^(?:ea|errora.*)$') { continue }
        $value = $part.Argument
        if ($null -eq $value -and $index + 1 -lt $elements.Count) { $value = $elements[$index + 1] }
        if ($value -isnot [System.Management.Automation.Language.StringConstantExpressionAst] -or
            $value.Value -notin 'Stop', 'Continue') { return $true }
    }
    return $false
}

# The commands whose errors can stay unseen: by their own options, by those of a command or an
# expression around them, or because a `try` can catch them.
function Get-SilencedCommands {
    param($ast)

    $names = [System.Collections.Generic.List[string]]::new()
    foreach ($command in $ast.FindAll({ param($node) $node -is [System.Management.Automation.Language.CommandAst] }, $true)) {
        $name = $command.GetCommandName()
        if ([string]::IsNullOrEmpty($name)) { continue }
        for ($outer = $command; $null -ne $outer; $outer = $outer.Parent) {
            if ($outer -is [System.Management.Automation.Language.TryStatementAst] -or
                ($outer -is [System.Management.Automation.Language.CommandBaseAst] -and (Test-SilencesErrors $outer))) {
                $names.Add($name.ToLowerInvariant())
                break
            }
        }
    }
    return ,$names.ToArray()
}

function Get-LastPipeline {
    param($ast)

    $none = [object[]]@()
    if ($null -eq $ast.EndBlock -or $ast.EndBlock.Statements.Count -eq 0) { return ,$none }
    $last = $ast.EndBlock.Statements[-1]
    if ($last -isnot [System.Management.Automation.Language.PipelineAst] -or $last.Background -or
        ($ast.Extent.Text -replace $loudPreference, '') -match $endsOrSilences) { return ,$none }
    $unsafe = $ast.Find({
        param($node)
        if ($node -is [System.Management.Automation.Language.CommandAst]) {
            if ($node.InvocationOperator -eq [System.Management.Automation.Language.TokenKind]::Dot) { return $true }
            $name = $node.GetCommandName()
            if ($null -eq $name) {
                return $node.CommandElements[0] -isnot [System.Management.Automation.Language.ScriptBlockExpressionAst]
            }
            $name = $name -replace '^.*[\\/]', ''
            if ($name -in $entersFolder) {
                for ($outer = $node.Parent; $null -ne $outer; $outer = $outer.Parent) {
                    if ($outer -is [System.Management.Automation.Language.TryStatementAst]) { return $true }
                }
                return Test-SilencesErrors $node
            }
            return $name -in $redefines
        }
        $node -is [System.Management.Automation.Language.ExitStatementAst] -or
        $node -is [System.Management.Automation.Language.ThrowStatementAst] -or
        $node -is [System.Management.Automation.Language.ReturnStatementAst] -or
        $node -is [System.Management.Automation.Language.BreakStatementAst] -or
        $node -is [System.Management.Automation.Language.ContinueStatementAst] -or
        $node -is [System.Management.Automation.Language.TrapStatementAst] -or
        $node -is [System.Management.Automation.Language.FunctionDefinitionAst]
    }, $true)
    if ($null -ne $unsafe) { return ,$none }

    $pipeline = [System.Collections.Generic.List[object]]::new()
    foreach ($element in $last.PipelineElements) {
        if ($element -isnot [System.Management.Automation.Language.CommandAst] -or
            $element.Redirections.Count -gt 0 -or (Test-SilencesErrors $element)) { return ,$none }
        # A command inside an argument or a script block can fail on its own.
        $inner = $element.Find({
            param($node)
            $node -is [System.Management.Automation.Language.CommandAst] -and $node -ne $element
        }, $true)
        if ($null -ne $inner) { return ,$none }
        $words = [System.Collections.Generic.List[object]]::new()
        foreach ($part in $element.CommandElements) {
            $literal = @(Convert-CommandElement $part @{})
            if ($literal.Count -eq 0 -or ($part -is [System.Management.Automation.Language.CommandParameterAst] -and
                    $null -ne $part.Argument)) { $literal = @($null) }
            foreach ($word in $literal) { $words.Add($word) }
        }
        $pipeline.Add($words.ToArray())
    }
    return ,$pipeline.ToArray()
}

function ConvertTo-RecognizedWord {
    param($element, $constants)

    $words = @(Convert-CommandElement $element $constants)
    if ($words.Count -gt 0 -and $null -ne $words[0]) { return $words }
    if ($element -is [System.Management.Automation.Language.ExpandableStringExpressionAst]) { return $element.Value }
    if ($element -is [System.Management.Automation.Language.ScriptBlockExpressionAst]) { return '{}' }
    $text = $element.Extent.Text
    return $text.Substring(0, [Math]::Min(200, $text.Length))
}

function Test-NativeExitGuard {
    param($statement)
    return (
        $statement -is [System.Management.Automation.Language.IfStatementAst] -and
        $statement.Extent.Text -match '^if\s*\(\s*\$LASTEXITCODE\s+-ne\s+0\s*\)\s*\{\s*exit\s+(?:\$LASTEXITCODE|[0-9]+)\s*;?\s*\}\s*$'
    )
}

# Value-only ASTs may be emitted, indexed or assigned to local variables.
# Explicit exceptions are [pscustomobject] casts and [Math]::Round on allowed data.
# Other calls/static members/casts, redirections, scoped writes and executable
# subexpressions are deliberately not represented here.
function Test-PureLocalExpression {
    param($expression)
    if ($expression -is [System.Management.Automation.Language.ConvertExpressionAst]) {
        return $expression.Type.TypeName.FullName -eq 'pscustomobject' -and
            (Test-PureLocalExpression $expression.Child)
    }
    if ($expression -is [System.Management.Automation.Language.HashtableAst]) {
        foreach ($pair in $expression.KeyValuePairs) {
            if (-not (Test-PureLocalExpression $pair.Item1) -or
                -not (Test-PureLocalStatement $pair.Item2)) { return $false }
        }
        return $true
    }
    if ($expression -is [System.Management.Automation.Language.InvokeMemberExpressionAst]) {
        if (-not $expression.Static -or
            $expression.Expression -isnot [System.Management.Automation.Language.TypeExpressionAst] -or
            $expression.Expression.TypeName.FullName -ne 'math' -or
            $expression.Member -isnot [System.Management.Automation.Language.StringConstantExpressionAst] -or
            $expression.Member.Value -ne 'Round') { return $false }
        foreach ($argument in $expression.Arguments) {
            if (-not (Test-PureLocalExpression $argument)) { return $false }
        }
        return $true
    }
    if ($expression -is [System.Management.Automation.Language.VariableExpressionAst]) {
        return -not $expression.Splatted -and $expression.VariablePath.IsUnscopedVariable
    }
    if ($expression -is [System.Management.Automation.Language.ConstantExpressionAst] -or
        $expression -is [System.Management.Automation.Language.StringConstantExpressionAst]) {
        return $true
    }
    if ($expression -is [System.Management.Automation.Language.IndexExpressionAst]) {
        return (Test-PureLocalExpression $expression.Target) -and (Test-PureLocalExpression $expression.Index)
    }
    if ($expression -is [System.Management.Automation.Language.BinaryExpressionAst]) {
        return (Test-PureLocalExpression $expression.Left) -and (Test-PureLocalExpression $expression.Right)
    }
    if ($expression -is [System.Management.Automation.Language.ArrayLiteralAst]) {
        foreach ($element in $expression.Elements) {
            if (-not (Test-PureLocalExpression $element)) { return $false }
        }
        return $true
    }
    if ($expression -is [System.Management.Automation.Language.ArrayExpressionAst]) {
        return Test-PureLocalBlock $expression.SubExpression
    }
    if ($expression -is [System.Management.Automation.Language.ParenExpressionAst]) {
        return Test-PureLocalStatement $expression.Pipeline
    }
    if ($expression -is [System.Management.Automation.Language.MemberExpressionAst] -and
        $expression -isnot [System.Management.Automation.Language.InvokeMemberExpressionAst] -and
        -not $expression.Static) {
        return (Test-PureLocalExpression $expression.Expression) -and
            ($expression.Member -is [System.Management.Automation.Language.StringConstantExpressionAst])
    }
    return $false
}

function Test-PureLocalBlock {
    param($block)
    if ($block.Traps.Count -gt 0) { return $false }
    foreach ($statement in $block.Statements) {
        if (-not (Test-PureLocalStatement $statement)) { return $false }
    }
    return $true
}

function Test-PureLocalStatement {
    param($statement)
    if ($statement -is [System.Management.Automation.Language.PipelineAst]) {
        return $statement.PipelineElements.Count -eq 1 -and
            (Test-PureLocalStatement $statement.PipelineElements[0])
    }
    if ($statement -is [System.Management.Automation.Language.CommandExpressionAst]) {
        return $statement.Redirections.Count -eq 0 -and
            (Test-PureLocalExpression $statement.Expression)
    }
    if ($statement -is [System.Management.Automation.Language.AssignmentStatementAst]) {
        return $statement.Operator -eq [System.Management.Automation.Language.TokenKind]::Equals -and
            $statement.Left -is [System.Management.Automation.Language.VariableExpressionAst] -and
            (Test-PureLocalExpression $statement.Left) -and (Test-PureLocalStatement $statement.Right)
    }
    if ($statement -is [System.Management.Automation.Language.ForEachStatementAst]) {
        return (Test-PureLocalExpression $statement.Variable) -and
            (Test-PureLocalStatement $statement.Condition) -and (Test-PureLocalBlock $statement.Body)
    }
    return $false
}

# An inventory loop may print strings that look like test commands. Prove its
# body is data-only rather than making the full-suite policy scan those strings.
# Do not relax Test-PureLocalStatement: scriptblock arguments and substitutions
# still must not contain commands. Parameters, redirects and dynamic invocation
# remain unsupported, including common parameters that overwrite bindings.
function Test-DataOutputLoop {
    param($statement)
    if ($statement -isnot [System.Management.Automation.Language.ForEachStatementAst] -or
        [int]$statement.Flags -ne 0 -or
        -not (Test-PureLocalExpression $statement.Variable) -or
        -not (Test-PureLocalStatement $statement.Condition) -or
        $statement.Body.Traps.Count -gt 0) { return $false }
    foreach ($item in $statement.Body.Statements) {
        if (Test-PureLocalStatement $item) { continue }
        if (Test-DataOutputLoop $item) { continue }
        if ($item -isnot [System.Management.Automation.Language.PipelineAst] -or
            $item.PipelineElements.Count -ne 1) { return $false }
        $background = $item.PSObject.Properties['Background']
        if ($background -ne $null -and $background.Value) { return $false }
        $command = $item.PipelineElements[0]
        if ($command -isnot [System.Management.Automation.Language.CommandAst] -or
            $command.GetCommandName() -ne 'Write-Output' -or
            $command.InvocationOperator -ne [System.Management.Automation.Language.TokenKind]::Unknown -or
            $command.Redirections.Count -gt 0) { return $false }
        foreach ($argument in ($command.CommandElements | Select-Object -Skip 1)) {
            if (-not (Test-PureLocalExpression $argument)) { return $false }
        }
    }
    return $true
}

function Write-Response {
    param($Response)

    # Budget before allocating JSON, not after. The reply schema contains
    # scalar fields, at most two nested arrays and small fixed records. Charge a
    # worst-case six bytes per UTF-16 code unit plus separators; keys have a
    # fixed small size.
    # This also bounds expansion from repeated local constants on the wire.
    $remaining = $maxFrameBytes - 512
    foreach ($value in $Response.Values) {
        if ($value -is [string]) {
            $remaining -= 6 * $value.Length + 4
        } elseif ($value -is [System.Collections.IList]) {
            $remaining -= 4
            foreach ($item in $value) {
                if ($item -is [string]) {
                    $remaining -= 6 * $item.Length + 4
                } elseif ($item -is [System.Collections.IList]) {
                    $remaining -= 4
                    foreach ($argument in $item) {
                        $remaining -= 6 * ([string]$argument).Length + 4
                        if ($remaining -lt 0) { break }
                    }
                } else {
                    $remaining -= 48
                }
                if ($remaining -lt 0) { break }
            }
        }
        if ($remaining -lt 0) { break }
    }
    if ($remaining -lt 0) {
        $Response = New-ParseFailureResponse $Response.id
    }
    $json = $Response | ConvertTo-Json -Compress -Depth 4
    if ($utf8.GetByteCount($json) -gt $maxFrameBytes) {
        $json = New-ParseFailureResponse $Response.id | ConvertTo-Json -Compress
    }
    $stdout.WriteLine($json)
}

function Invoke-ResolveRequest {
    param($Request)

    $application = $null
    if ($PSVersionTable.PSVersion.ToString() -ceq $Request.powershell_version -and
        $PSNativeCommandArgumentPassing -in @('Standard', 'Windows') -and
        $PSNativeCommandArgumentPassing.ToString() -ceq $Request.native_argument_mode) {
        # Accept only the literal name certified by syntax analysis, not script
        # text. Resolution never evaluates it or imports modules.
        $application = Resolve-ApplicationAgainstState $Request.command_name $Request.resolution
    }
    return @{ id = $Request.id; status = 'resolved'; resolved_application = $application }
}

function Resolve-ApplicationAgainstState {
    param([string]$CommandName, $Resolution)

    if (
        [string]::IsNullOrEmpty($CommandName) -or
        $Resolution -eq $null -or
        [string]::IsNullOrEmpty($Resolution.cwd) -or
        $Resolution.path -eq $null -or
        $Resolution.pathext -eq $null
    ) {
        return $null
    }

    $previousLocation = Get-Location
    $previousPath = $env:PATH
    $previousPathExt = $env:PATHEXT
    $previousAutoLoadingPreference = $global:PSModuleAutoLoadingPreference
    try {
        $env:PATH = [string]$Resolution.path
        $env:PATHEXT = [string]$Resolution.pathext
        Set-Location -LiteralPath ([string]$Resolution.cwd)
        if ((Get-Location).Provider.Name -ne 'FileSystem') {
            return $null
        }

        # Do not filter by CommandType while resolving: the first PowerShell-visible command must
        # itself be an application, otherwise an alias, function, cmdlet, or builtin shadows it.
        # Lookup must never import a module and execute its initialization code.
        # Get-Command's discovery consults global session state, not this function's scope.
        $global:PSModuleAutoLoadingPreference = 'None'
        $matches = @(Microsoft.PowerShell.Core\Get-Command -Name $CommandName -ErrorAction Stop)
        if ($matches.Count -eq 0 -or $matches[0].CommandType -ne 'Application') {
            return $null
        }

        $applicationPath = $matches[0].Path
        if ([string]::IsNullOrEmpty($applicationPath)) {
            $applicationPath = $matches[0].Source
        }
        return $applicationPath
    } catch {
        return $null
    } finally {
        $global:PSModuleAutoLoadingPreference = $previousAutoLoadingPreference
        if ($previousPath -eq $null) {
            Remove-Item Env:PATH -ErrorAction SilentlyContinue
        } else {
            $env:PATH = $previousPath
        }
        if ($previousPathExt -eq $null) {
            Remove-Item Env:PATHEXT -ErrorAction SilentlyContinue
        } else {
            $env:PATHEXT = $previousPathExt
        }
        # A restoration error must escape the request and terminate this host. Rust
        # discards a broken transport rather than receiving proof from altered state.
        Set-Location -LiteralPath $previousLocation.Path -ErrorAction Stop
    }
}

function Convert-ScalarConstantExpression {
    param($element)

    if ($element -is [System.Management.Automation.Language.StringConstantExpressionAst]) {
        return @($element.Value)
    }

    if ($element -is [System.Management.Automation.Language.ExpandableStringExpressionAst]) {
        if ($element.NestedExpressions.Count -gt 0) {
            return $null
        }
        return @($element.Value)
    }

    if ($element -is [System.Management.Automation.Language.ConstantExpressionAst]) {
        if ($element.Value -eq $null -or $element.Value -isnot [System.ValueType]) {
            return $null
        }
        return @($element.Value.ToString())
    }

    return $null
}

function Add-LocalScalarConstant {
    param($assignment, $localConstants)

    $key = Get-LocalVariableKey $assignment.Left
    if ($null -eq $key) { return $false }

    $commandExpression = $assignment.Right
    if (-not ($commandExpression -is [System.Management.Automation.Language.CommandExpressionAst])) {
        return $false
    }
    if ($commandExpression.Redirections.Count -gt 0) {
        return $false
    }
    $value = @(Convert-ScalarConstantExpression $commandExpression.Expression)
    if ($value.Count -ne 1 -or $null -eq $value[0]) {
        return $false
    }

    $localConstants[$key] = $value[0]
    return $true
}

function Add-CommandOutputAssignment {
    param($assignment, $commands, $localConstants, $commandOutputVariables)

    $key = Get-LocalVariableKey $assignment.Left
    if ($null -eq $key) { return $false }

    if (-not (Add-CommandsFromPipelineBase $assignment.Right $commands $localConstants)) {
        return $false
    }

    $null = $localConstants.Remove($key)
    $commandOutputVariables[$key] = $true
    return $true
}

function Test-IsBareCommandOutputRead {
    param($statement, $commandOutputVariables)

    if (
        -not ($statement -is [System.Management.Automation.Language.PipelineAst]) -or
        $statement.PipelineElements.Count -ne 1
    ) {
        return $false
    }

    $element = $statement.PipelineElements[0]
    if (
        -not ($element -is [System.Management.Automation.Language.CommandExpressionAst]) -or
        $element.Redirections.Count -gt 0
    ) {
        return $false
    }

    $key = Get-LocalVariableKey $element.Expression
    return $null -ne $key -and $commandOutputVariables.ContainsKey($key)
}

function Convert-CommandElement {
    param($element, $localConstants)

    # Accept only literal-ish command elements. Variable expansion, subexpressions, splats,
    # and other dynamic forms return $null so the whole request becomes unsupported.
    if ($element -is [System.Management.Automation.Language.StringConstantExpressionAst]) {
        return @($element.Value)
    }

    if ($element -is [System.Management.Automation.Language.ExpandableStringExpressionAst]) {
        if ($element.NestedExpressions.Count -gt 0) {
            return $null
        }
        return @($element.Value)
    }

    if ($element -is [System.Management.Automation.Language.ConstantExpressionAst]) {
        return @($element.Value.ToString())
    }

    if ($element -is [System.Management.Automation.Language.CommandParameterAst]) {
        if ($element.Argument -eq $null) {
            return @('-' + $element.ParameterName)
        }

        if ($element.Argument -is [System.Management.Automation.Language.StringConstantExpressionAst]) {
            return @(('-' + $element.ParameterName), $element.Argument.Value)
        }

        if ($element.Argument -is [System.Management.Automation.Language.ConstantExpressionAst]) {
            return @(('-' + $element.ParameterName), $element.Argument.Value.ToString())
        }

        if ($element.Argument -is [System.Management.Automation.Language.VariableExpressionAst]) {
            $value = @(Convert-CommandElement $element.Argument $localConstants)
            if ($value.Count -ne 1 -or $null -eq $value[0]) {
                return $null
            }
            return @(('-' + $element.ParameterName), $value[0])
        }

        return $null
    }

    if ($element -is [System.Management.Automation.Language.VariableExpressionAst]) {
        $key = Get-LocalVariableKey $element
        if ($null -eq $key) { return $null }
        if (-not $localConstants.ContainsKey($key)) {
            return $null
        }
        return @($localConstants[$key])
    }

    # A comma list such as `Get-ChildItem src,tests` passes every element to one
    # parameter. Each element must itself be literal-ish; one word per element.
    if ($element -is [System.Management.Automation.Language.ArrayLiteralAst]) {
        $words = [System.Collections.ArrayList]::new()
        foreach ($item in $element.Elements) {
            $converted = @(Convert-CommandElement $item $localConstants)
            if ($converted.Count -ne 1 -or $null -eq $converted[0]) {
                return $null
            }
            $null = $words.Add($converted[0])
        }
        return $words.ToArray()
    }

    # `("text")` and `@("a", "b")` stand for the literals inside.
    $inner = $null
    if ($element -is [System.Management.Automation.Language.ParenExpressionAst]) {
        $inner = $element.Pipeline
    } elseif ($element -is [System.Management.Automation.Language.ArrayExpressionAst] -and
        $element.SubExpression.Statements.Count -eq 1 -and $element.SubExpression.Traps.Count -eq 0) {
        $inner = $element.SubExpression.Statements[0]
    }
    if ($inner -is [System.Management.Automation.Language.PipelineAst] -and
        -not $inner.Background -and $inner.PipelineElements.Count -eq 1) {
        $value = $inner.PipelineElements[0]
        if ($value -is [System.Management.Automation.Language.CommandExpressionAst] -and
            $value.Redirections.Count -eq 0) {
            return Convert-CommandElement $value.Expression $localConstants
        }
    }

    return $null
}

function Convert-DirectCommandElement {
    param($element, [bool]$AllowCanonicalIntegers = $false)

    if ($element -is [System.Management.Automation.Language.StringConstantExpressionAst]) {
        # PowerShell 7 expands an unquoted leading `~` (for example `~` or `~/src`) to the home
        # directory before starting a native command, so the source text is not the argv the
        # process receives. Quoted `'~'` stays literal and remains eligible.
        if (
            $element.StringConstantType -eq [System.Management.Automation.Language.StringConstantType]::BareWord -and
            ($element.Value.StartsWith('~') -or
                ($element.Value.StartsWith('-') -and $element.Value.Contains(':')))
        ) {
            return $null
        }
        return @($element.Value)
    }

    if ($element -is [System.Management.Automation.Language.ExpandableStringExpressionAst]) {
        if ($element.NestedExpressions.Count -gt 0) {
            return $null
        }
        return @($element.Value)
    }

    # Resource admission may inspect canonical decimal integers such as the 0
    # in --retries 0. Keep the stricter direct-execution candidate unchanged.
    # Reject alternate spellings, suffixes and non-integer expressions rather
    # than guessing how native argument conversion would format them.
    if (
        $AllowCanonicalIntegers -and
        $element -is [System.Management.Automation.Language.ConstantExpressionAst] -and
        ($element.Value -is [int] -or $element.Value -is [long]) -and
        $element.Extent.Text -cmatch '^(0|[1-9][0-9]*)$' -and
        $element.Extent.Text -ceq $element.Value.ToString([System.Globalization.CultureInfo]::InvariantCulture)
    ) {
        return @($element.Extent.Text)
    }

    if ($element -is [System.Management.Automation.Language.CommandParameterAst]) {
        # A parameter with an attached argument can have native tokenization semantics that are
        # not represented by two argv values (for example -Name:value). Fail closed.
        if ($element.Argument -ne $null -or $element.ParameterName.Contains(':')) {
            return $null
        }
        return @('-' + $element.ParameterName)
    }

    # ConstantExpressionAst and every other expression form are intentionally excluded from the
    # direct candidate even though the broader safety parser can still inspect some of them.
    return $null
}

function Get-StandaloneCommand {
    param($ast, [bool]$AllowCallOperator = $false)

    if ($ast.EndBlock.Statements.Count -ne 1) {
        return $null
    }

    return (Get-SinglePipelineCommand $ast.EndBlock.Statements[0] $AllowCallOperator)
}

function Get-SinglePipelineCommand {
    param($pipeline, [bool]$AllowCallOperator = $false)

    if (-not ($pipeline -is [System.Management.Automation.Language.PipelineAst])) {
        return $null
    }
    $backgroundProperty = $pipeline.PSObject.Properties['Background']
    if ($backgroundProperty -ne $null -and $backgroundProperty.Value) {
        return $null
    }
    if ($pipeline.PipelineElements.Count -ne 1) {
        return $null
    }

    $command = $pipeline.PipelineElements[0]
    if (-not ($command -is [System.Management.Automation.Language.CommandAst])) {
        return $null
    }
    if ($command.Redirections.Count -gt 0) {
        return $null
    }
    if (
        $command.InvocationOperator -ne $null -and
        $command.InvocationOperator -ne [System.Management.Automation.Language.TokenKind]::Unknown -and
        (-not $AllowCallOperator -or
            $command.InvocationOperator -ne [System.Management.Automation.Language.TokenKind]::Ampersand)
    ) {
        return $null
    }

    return $command
}

function Get-DirectArgvCandidate {
    param($command, [bool]$AllowCanonicalIntegers = $false)

    if ($command -eq $null) {
        return $null
    }

    $argv = [System.Collections.ArrayList]::new()
    foreach ($element in $command.CommandElements) {
        $converted = Convert-DirectCommandElement $element $AllowCanonicalIntegers
        if ($converted -eq $null) {
            return $null
        }
        foreach ($word in @($converted)) { $null = $argv.Add($word) }
    }
    if ($argv.Count -eq 0 -or [string]::IsNullOrEmpty($argv[0])) {
        return $null
    }
    # Prevent PowerShell's function-output unrolling from turning a one-token argv into a scalar.
    return ,$argv.ToArray()
}

function Convert-PipelineElement {
    param($element, $localConstants)

    if ($element -is [System.Management.Automation.Language.CommandAst]) {
        # Redirections and invocation operators make the command harder to classify safely,
        # so reject them rather than trying to normalize them.
        if ($element.Redirections.Count -gt 0) {
            return $null
        }

        if (
            $element.InvocationOperator -ne $null -and
            $element.InvocationOperator -ne [System.Management.Automation.Language.TokenKind]::Unknown
        ) {
            return $null
        }

        $parts = [System.Collections.ArrayList]::new()
        foreach ($commandElement in $element.CommandElements) {
            if ($commandElement -is [System.Management.Automation.Language.ScriptBlockExpressionAst] -and
                $element.GetCommandName() -in @('Where-Object', 'where', '?', 'ForEach-Object', '%')) {
                $block = $commandElement.ScriptBlock
                if ($block.ParamBlock -ne $null -or $block.BeginBlock -ne $null -or
                    $block.ProcessBlock -ne $null -or $block.DynamicParamBlock -ne $null -or
                    $block.UsingStatements.Count -gt 0 -or
                    ($block.PSObject.Properties['CleanBlock'] -ne $null -and $block.CleanBlock -ne $null) -or
                    -not (Test-PureLocalBlock $block.EndBlock)) { return $null }
                continue
            }
            $converted = Convert-CommandElement $commandElement $localConstants
            if ($converted -eq $null) {
                return $null
            }
            foreach ($word in @($converted)) { $null = $parts.Add($word) }
        }
        # Common parameters can overwrite bindings during pipeline execution, even
        # when the cmdlet itself only reads files. Reject their aliases and abbreviated
        # forms rather than substituting stale values later in this script.
        foreach ($commandElement in $element.CommandElements) {
            if ($localConstants.Count -gt 0 -and $commandElement -is [System.Management.Automation.Language.CommandParameterAst]) {
                $parameter = $commandElement.ParameterName.ToLowerInvariant()
                if ($parameter -in @('ov', 'ev', 'wv', 'iv', 'pv') -or
                    @('outvariable', 'errorvariable', 'warningvariable', 'informationvariable', 'pipelinevariable').Where({ $_.StartsWith($parameter) }).Count -gt 0) {
                    return $null
                }
            }
        }
        return $parts
    }

    if ($element -is [System.Management.Automation.Language.CommandExpressionAst]) {
        if ($element.Redirections.Count -gt 0) {
            return $null
        }

        # Allow a parenthesized single pipeline element like "(Get-Content foo.rs -Raw)" so
        # the caller still sees the inner command words. More complex expressions stay unsupported.
        if ($element.Expression -is [System.Management.Automation.Language.ParenExpressionAst]) {
            $innerPipeline = $element.Expression.Pipeline
            if ($innerPipeline -and $innerPipeline.PipelineElements.Count -eq 1) {
                return Convert-PipelineElement $innerPipeline.PipelineElements[0] $localConstants
            }
        }

        if (Test-PureLocalExpression $element.Expression) {
            # A value expression emits data but invokes no command.
            $values = @(Convert-CommandElement $element.Expression $localConstants)
            if ($values.Count -gt 0 -and $null -ne $values[0]) { return @('Write-Output') + $values }
            return @('Write-Output')
        }

        return $null
    }

    return $null
}

function Add-CommandsFromPipelineAst {
    param($pipeline, $commands, $localConstants)

    if ($pipeline.PipelineElements.Count -eq 0) {
        return $false
    }

    foreach ($element in $pipeline.PipelineElements) {
        $words = Convert-PipelineElement $element $localConstants
        if ($words -eq $null -or $words.Count -eq 0) {
            return $false
        }
        $null = $commands.Add($words)
        # A command can update automatic state or variables via host defaults.
        $localConstants.Clear()
    }

    return $true
}

function Add-CommandsFromPipelineChain {
    param($chain, $commands, $localConstants)

    if (-not (Add-CommandsFromPipelineBase $chain.LhsPipelineChain $commands $localConstants)) {
        return $false
    }

    if (-not (Add-CommandsFromPipelineAst $chain.RhsPipeline $commands $localConstants)) {
        return $false
    }

    return $true
}

function Add-CommandsFromPipelineBase {
    param($pipeline, $commands, $localConstants)

    if ($pipeline -is [System.Management.Automation.Language.PipelineAst]) {
        return Add-CommandsFromPipelineAst $pipeline $commands $localConstants
    }

    if ($pipeline -is [System.Management.Automation.Language.PipelineChainAst]) {
        return Add-CommandsFromPipelineChain $pipeline $commands $localConstants
    }

    return $false
}

# A conditional runs at most the commands in its conditions and branches, so
# lowering all of them covers whichever path executes. Branches may hold only
# pipelines: assignments, loops, exits and nested control flow stay unsupported.
function Add-CommandsFromIfStatement {
    param($statement, $commands, $localConstants)

    foreach ($clause in $statement.Clauses) {
        if (-not (Add-CommandsFromPipelineBase $clause.Item1 $commands $localConstants) -or
            -not (Add-CommandsFromStatementBlock $clause.Item2 $commands $localConstants)) {
            return $false
        }
    }
    if ($statement.ElseClause -ne $null -and
        -not (Add-CommandsFromStatementBlock $statement.ElseClause $commands $localConstants)) {
        return $false
    }
    return $true
}

function Add-CommandsFromStatementBlock {
    param($block, $commands, $localConstants)

    if ($block.Traps.Count -gt 0) {
        return $false
    }
    foreach ($statement in $block.Statements) {
        if (-not (Add-CommandsFromPipelineBase $statement $commands $localConstants)) {
            return $false
        }
    }
    return $true
}

# This script stays alive so the Rust caller can amortize PowerShell startup across
# many parse requests. Each request and response is one compact JSON line.
while (($requestLine = $stdin.ReadLine()) -ne $null) {
    $request = $null
    try {
        if ($utf8.GetByteCount($requestLine) -gt $maxFrameBytes) { break }
        $request = $requestLine | ConvertFrom-Json
    } catch {
        Write-Response (New-ParseFailureResponse $null)
        continue
    }

    # We process requests serially, but still echo the id back so the Rust side can
    # detect protocol desyncs instead of silently trusting mixed stdout.
    $requestId = $request.id
    if ($request.operation -ceq 'resolve') {
        Write-Response (Invoke-ResolveRequest $request)
        continue
    }
    $payload = $request.payload
    if ($request.operation -cne 'syntax' -or [string]::IsNullOrEmpty($payload)) {
        Write-Response (New-ParseFailureResponse $requestId)
        continue
    }

    try {
        $source =
            [System.Text.Encoding]::Unicode.GetString(
                [System.Convert]::FromBase64String($payload)
            )
    } catch {
        Write-Response (New-ParseFailureResponse $requestId)
        continue
    }

    Write-Response (Invoke-ParseRequest -RequestId $requestId -Source $source)
}
