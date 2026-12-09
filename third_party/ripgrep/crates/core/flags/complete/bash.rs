/*!
Provides completions for ripgrep's CLI for the bash shell.
*/

use crate::flags::{CompletionType, defs::FLAGS};

const TEMPLATE_FULL: &'static str = r#"
_rg() {
  local i cur item kind choices
  COMPREPLY=()
  cur="${COMP_WORDS[COMP_CWORD]}"
  kind=
  choices=

  # An option-looking word may be the value of a preceding option.
  for ((i = 1; i < COMP_CWORD; i++)); do
    item="${COMP_WORDS[i]}"
    if [[ -n $kind ]]; then
      kind=
      continue
    fi
    case "$item" in
      --) return 0 ;;
!CASES!
    esac
  done

  if [[ -n $kind ]]; then
    # Only positional arguments should fall back to Bash defaults.
    compopt +o bashdefault +o default
    case "$kind" in
      filename)
        compopt -o filenames
        while IFS= read -r item; do
          COMPREPLY+=("$item")
        done < <(compgen -f -- "$cur")
        ;;
      executable)
        compopt -o filenames
        while IFS= read -r item; do
          if type -P -- "$item" >/dev/null; then
            COMPREPLY+=("$item")
          fi
        done < <(compgen -c -- "$cur")
        ;;
      filetype)
        while IFS= read -r item; do
          item="${item%%:*}"
          if [[ $item == "$cur"* ]]; then
            COMPREPLY+=("$item")
          fi
        done < <(printf "%s\n" all; "${COMP_WORDS[0]}" --type-list)
        ;;
      choices)
        while IFS= read -r item; do
          COMPREPLY+=("$item")
        done < <(compgen -W "$choices" -- "$cur")
        ;;
    esac
  elif [[ $cur == -* || $COMP_CWORD -eq 1 ]]; then
    while IFS= read -r item; do
      COMPREPLY+=("$item")
    done < <(compgen -W "!OPTS!" -- "$cur")
  fi
  return 0
}

complete -F _rg -o bashdefault -o default rg
"#;

/// Generate completions for Bash.
///
/// Note that these completions are based on what was produced for ripgrep <=13
/// using Clap 2.x. Improvements on this are welcome.
pub(crate) fn generate() -> String {
    let mut opts = String::new();
    for flag in FLAGS.iter() {
        opts.push_str("--");
        opts.push_str(flag.name_long());
        opts.push(' ');
        if let Some(short) = flag.name_short() {
            opts.push('-');
            opts.push(char::from(short));
            opts.push(' ');
        }
        if let Some(name) = flag.name_negated() {
            opts.push_str("--");
            opts.push_str(name);
            opts.push(' ');
        }
    }
    let encodings = super::encoding_names().join(" ");

    let mut cases = String::new();
    for flag in FLAGS.iter().filter(|flag| !flag.is_switch()) {
        let choices = flag.doc_choices();
        let action = match flag.completion_type() {
            CompletionType::Filename => "kind=filename".to_string(),
            CompletionType::Executable => "kind=executable".to_string(),
            CompletionType::Filetype => "kind=filetype".to_string(),
            CompletionType::Encoding => {
                format!("kind=choices; choices='{encodings}'")
            }
            CompletionType::Other if !choices.is_empty() => {
                let choices = choices.join(" ").replace('\'', "'\\''");
                format!("kind=choices; choices='{choices}'")
            }
            CompletionType::Other => "kind=other".to_string(),
        };

        let mut names = format!("--{}", flag.name_long());
        if let Some(short) = flag.name_short() {
            names.push_str("|-");
            names.push(char::from(short));
        }
        for alias in flag.aliases() {
            names.push_str("|--");
            names.push_str(alias);
        }
        cases.push_str(&format!("      {names}) {action} ;;\n"));
    }

    TEMPLATE_FULL
        .replace("!OPTS!", &opts)
        .replace("!CASES!", cases.trim_end())
        .trim_start()
        .to_string()
}
