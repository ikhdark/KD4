/*!
Provides completions for ripgrep's CLI for the nushell shell.
*/

use crate::flags::{CompletionType, defs::FLAGS};

const PRELUDE: &'static str = r#"
# Decode quoted literal values only. Never evaluate a shell expression.
def rg-type-literal [word: string] {
  if ($word | str starts-with '"') {
    try { $word | from nuon } catch { $word }
  } else {
    $word | str replace -r "(?s)^'(.+)'$" '$1' | str replace -r '(?s)^`(.+)`$' '$1'
  }
}

def "nu-complete rg types" [place: any] {
  # Newer shells provide the command as words, including the current one.
  # Older shells supply a context string. Read literal words, never evaluate it.
  let words = if ($place | describe) == 'string' {
    # Stop at the first nonliteral word; do not pick up flags from inside a
    # subexpression, comment or another command in legacy context strings.
    # Allow glob classes and alternatives, but not open groups spanning words.
    let glob = "\\[[^\\s\\[\\]()$'\"`]+\\]|\\{[^\\s{}()$'\"`]+\\}"
    let word = ("(?:[^\\s'\"`$(){}\\[\\]|;<>#]|" + $glob + "|'[^']*'|\"(?:[^\"\\\\]|\\\\.)*\"|`[^`]*`)+")
    let prefix = ($place | parse -r ('^(?P<prefix>\s*(?:' + $word + '\s+)*)') | first | get prefix)
    $prefix | parse -r ('(?P<word>' + $word + ')\s+') | each {|token| $token.word }
  } else {
    $place.command | drop 1
  }
  mut type_args = []
  mut pending = ''
  for word in ($words | skip 1) {
    if $pending != '' {
      if $pending in ['--type-add' '--type-clear'] {
        let value = (rg-type-literal $word)
        $type_args = ($type_args | append ($pending + '=' + $value))
      }
      $pending = ''
    } else if $word == '--' {
      break
    } else if $word =~ '!SEPARATE_VALUE!' {
      $pending = $word
    } else if $word == '--no-config' {
      $type_args = ($type_args | append $word)
    } else if $word =~ '^--type-(add|clear)=.+' {
      let name = ($word | split row '=' | first)
      let value = (rg-type-literal ($word | str replace -r '^--type-(add|clear)=' ''))
      let arg = ($name + '=' + $value)
      $type_args = ($type_args | append $arg)
    }
  }
  ^rg ...$type_args --type-list
  | lines
  | split column ": "
  | rename value description
  | update value { str trim }
}

export extern "rg" [
  pattern?: string # The pattern to search for
  ...paths: path # The paths to search
"#;

const TEMPLATE_CHOICES: &'static str =
    "def \"nu-complete rg !LONG!\" [] { [!CHOICES!] }\n";

/// Generate completions for Nushell.
///
/// Reference: <https://www.nushell.sh/book/custom_completions.html>
pub(crate) fn generate() -> String {
    let mut helpers = String::new();
    let mut flags = String::new();
    for flag in FLAGS.iter() {
        let doc = flag.doc_short().replace('\n', " ");
        let short = match flag.name_short() {
            None => "".to_string(),
            Some(byte) => format!("(-{})", char::from(byte)),
        };
        let long = flag.name_long();

        let mut completion = format!("  --{long}{short}");
        if !flag.is_switch() {
            let value_type = match flag.completion_type() {
                CompletionType::Filename => "path".to_string(),
                CompletionType::Filetype => {
                    "string@\"nu-complete rg types\"".to_string()
                }
                CompletionType::Other if !flag.doc_choices().is_empty() => {
                    let choices = flag
                        .doc_choices()
                        .iter()
                        .map(|choice| format!("\"{choice}\""))
                        .collect::<Vec<String>>()
                        .join(", ");
                    helpers.push_str(
                        &TEMPLATE_CHOICES
                            .replace("!LONG!", long)
                            .replace("!CHOICES!", &choices),
                    );
                    format!("string@\"nu-complete rg {long}\"")
                }
                _ => "string".to_string(),
            };
            completion.push_str(&format!(": {value_type}"));
        }
        completion.push_str(&format!(" # {doc}"));
        completion.push('\n');
        flags.push_str(&completion);

        if let Some(negated) = flag.name_negated() {
            let doc = super::negation_doc(long);
            flags.push_str(&format!("  --{negated} # {doc}\n"));
        }
    }

    let mut out = String::new();
    out.push_str(&helpers);
    out.push_str(
        &PRELUDE.replace("!SEPARATE_VALUE!", &super::separate_value_pattern()),
    );
    out.push_str(&flags);
    out.push_str("]\n");
    out
}
