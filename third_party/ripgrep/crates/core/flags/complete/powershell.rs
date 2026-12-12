/*!
Provides completions for ripgrep's CLI for PowerShell.
*/

use crate::flags::{CompletionType, defs::FLAGS};

const TEMPLATE: &'static str = r#"
using namespace System.Management.Automation
using namespace System.Management.Automation.Language

Register-ArgumentCompleter -Native -CommandName 'rg' -ScriptBlock {
  param([string]$wordToComplete, $commandAst, $cursorPosition)
  # Ripgrep distinguishes options like -t and -T; not all options take values.
  $valueOptions = [hashtable]::new([StringComparer]::Ordinal)
!VALUE_OPTIONS!

  $valueSpec = $null
  $valueName = ''
  $typeArgs = [System.Collections.Generic.List[string]]::new()
  $literalContext = $true
  $hasPositional = $false
  for ($i = 1; $i -lt $commandAst.CommandElements.Count; $i++) {
    $element = $commandAst.CommandElements[$i]
    if ($element.Extent.EndOffset -ge $cursorPosition) { break }
    $token = $element.Extent.Text
    if ($element -is [ConstantExpressionAst]) {
      $token = [string]$element.Value
    } elseif ($element -isnot [CommandParameterAst] -or $null -ne $element.Argument) {
      # Do not invoke arbitrary expressions or guess how many arguments they yield.
      $literalContext = $false
    }
    if ($null -ne $valueSpec) {
      if ($valueName -ceq '--type-add' -or $valueName -ceq '--type-clear') {
        $typeArgs.Add("$valueName=$token")
      }
      $valueSpec = $null
      continue
    }

    if ($token -ceq '--' -or $token -ceq '--%') {
      [CompletionCompleters]::CompleteFilename($wordToComplete)
      return
    }
    if ($token.StartsWith('--')) {
      $equals = $token.IndexOf('=')
      if ($equals -lt 0) {
        if ($token -ceq '--no-config') { $typeArgs.Add($token) }
        $valueName = $token
        $valueSpec = $valueOptions[$token]
      } else {
        $name = $token.Substring(0, $equals)
        if ($name -ceq '--type-add' -or $name -ceq '--type-clear') {
          $typeArgs.Add($token)
        }
      }
    } elseif ($token.StartsWith('-')) {
      # Short switches can be grouped. The first value option consumes the rest.
      for ($j = 1; $j -lt $token.Length; $j++) {
        $short = $token[$j]
        $spec = $valueOptions["-$short"]
        if ($null -ne $spec) {
          if ($j -eq $token.Length - 1) {
            $valueName = "-$short"
            $valueSpec = $spec
          }
          break
        }
        if (!'!SHORT_SWITCHES!'.Contains($short)) { break }
      }
    } else {
      $hasPositional = $true
    }
  }

  $value = $wordToComplete
  $prefix = ''
  if ($null -eq $valueSpec -and $wordToComplete.StartsWith('--')) {
    $equals = $wordToComplete.IndexOf('=')
    if ($equals -ge 0) {
      $valueSpec = $valueOptions[$wordToComplete.Substring(0, $equals)]
      $prefix = $wordToComplete.Substring(0, $equals + 1)
      $value = $wordToComplete.Substring($equals + 1)
    }
  }

  if ($null -ne $valueSpec) {
    if ($valueSpec -is [string] -and $valueSpec -eq 'filename') {
      foreach ($match in [CompletionCompleters]::CompleteFilename($value)) {
        [CompletionResult]::new(($prefix + $match.CompletionText),
          $match.ListItemText, $match.ResultType, $match.ToolTip)
      }
      return
    }

    $value = $value.Trim([char[]]@(34, 39))
    $choices = @()
    if ($valueSpec -is [array]) {
      $choices = $valueSpec
    } elseif ($valueSpec -eq 'filetype') {
      $typeFlags = @()
      if ($literalContext) { $typeFlags = $typeArgs.ToArray() }
      $choices = @('all'; (& ($commandAst.GetCommandName()) @typeFlags --type-list) -replace ':.*$', '')
    } elseif ($valueSpec -eq 'executable') {
      $choices = Get-Command -Name ([WildcardPattern]::Escape($value) + '*') `
        -CommandType Application -ErrorAction SilentlyContinue |
        Select-Object -ExpandProperty Name
    }
    foreach ($choice in ($choices | Sort-Object -Unique)) {
      if ($choice.StartsWith($value, [StringComparison]::OrdinalIgnoreCase)) {
        $text = $choice
        if ($text -match '[^A-Za-z0-9_.:-]') { $text = "'" + $text.Replace("'", "''") + "'" }
        [CompletionResult]::new(($prefix + $text), $choice, [CompletionResultType]::ParameterValue, $choice)
      }
    }
    return
  }

  if (($wordToComplete -or $hasPositional) -and !$wordToComplete.StartsWith('-')) {
    [CompletionCompleters]::CompleteFilename($wordToComplete)
    return
  }

  $completions = @(
!FLAGS!
  )
  $completions.Where{
    $_.CompletionText.StartsWith($wordToComplete, [StringComparison]::OrdinalIgnoreCase)
  } | Sort-Object -Property ListItemText
}
"#;

const TEMPLATE_FLAG: &'static str = "[CompletionResult]::new('!DASH_NAME!', '!NAME!', [CompletionResultType]::ParameterName, '!DOC!')";

/// Generate completions for PowerShell.
///
/// Note that these completions are based on what was produced for ripgrep <=13
/// using Clap 2.x. Improvements on this are welcome.
pub(crate) fn generate() -> String {
    let mut flags = String::new();
    let mut value_options = String::new();
    let mut short_switches = String::from("hV");
    for (i, flag) in FLAGS.iter().enumerate() {
        let doc = flag.doc_short().replace("'", "''");

        let dash_name = format!("--{}", flag.name_long());
        let name = flag.name_long();
        if i > 0 {
            flags.push('\n');
        }
        flags.push_str("      ");
        flags.push_str(
            &TEMPLATE_FLAG
                .replace("!DASH_NAME!", &dash_name)
                .replace("!NAME!", &name)
                .replace("!DOC!", &doc),
        );

        if let Some(byte) = flag.name_short() {
            let dash_name = format!("-{}", char::from(byte));
            let name = char::from(byte).to_string();
            flags.push_str("\n      ");
            flags.push_str(
                &TEMPLATE_FLAG
                    .replace("!DASH_NAME!", &dash_name)
                    .replace("!NAME!", &name)
                    .replace("!DOC!", &doc),
            );
        }

        if let Some(negated) = flag.name_negated() {
            let dash_name = format!("--{negated}");
            flags.push_str("\n      ");
            flags.push_str(
                &TEMPLATE_FLAG
                    .replace("!DASH_NAME!", &dash_name)
                    .replace("!NAME!", &negated)
                    .replace("!DOC!", &super::negation_doc(name)),
            );
        }

        if flag.is_switch() {
            if let Some(byte) = flag.name_short() {
                short_switches.push(char::from(byte));
            }
        } else {
            let spec = match flag.completion_type() {
                CompletionType::Filename => "'filename'".to_string(),
                CompletionType::Executable => "'executable'".to_string(),
                CompletionType::Filetype => "'filetype'".to_string(),
                CompletionType::Encoding => powershell_choices(
                    super::encoding_names().iter().map(String::as_str),
                ),
                CompletionType::Other => {
                    powershell_choices(flag.doc_choices().iter().copied())
                }
            };
            value_options.push_str(&format!(
                "  $valueOptions['{dash_name}'] = {spec}\n",
            ));
            if let Some(byte) = flag.name_short() {
                let short = char::from(byte);
                value_options.push_str(&format!(
                    "  $valueOptions['-{short}'] = $valueOptions['{dash_name}']\n",
                ));
            }
            for alias in flag.aliases() {
                value_options.push_str(&format!(
                    "  $valueOptions['--{alias}'] = $valueOptions['{dash_name}']\n",
                ));
            }
        }
    }
    TEMPLATE
        .trim_start()
        .replace("!FLAGS!", &flags)
        .replace("!VALUE_OPTIONS!", value_options.trim_end())
        .replace("!SHORT_SWITCHES!", &short_switches)
}

fn powershell_choices<'a>(choices: impl Iterator<Item = &'a str>) -> String {
    let choices = choices
        .map(|choice| format!("'{}'", choice.replace('\'', "''")))
        .collect::<Vec<_>>()
        .join(", ");
    format!("@({choices})")
}
