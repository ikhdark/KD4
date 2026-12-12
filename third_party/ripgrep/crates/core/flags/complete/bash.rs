/*!
Provides completions for ripgrep's CLI for the bash shell.
*/

use crate::flags::{CompletionType, defs::FLAGS};

const TEMPLATE_FULL: &'static str = r#"
# Read literal words through the cursor. COMP_WORDS alone cannot distinguish
# --flag=value from --flag = value when '=' is a Readline word break.
_rg_completion_words() {
  local line="${COMP_LINE:0:COMP_POINT}" ch quote= word= started=0 j
  for ((j = 0; j < ${#line}; j++)); do
    ch="${line:j:1}"
    if [[ $quote == "'" ]]; then
      if [[ $ch == "$quote" ]]; then quote=; else word+="$ch"; fi
      continue
    fi
    case "$ch" in
      \\)
        ((++j < ${#line})) || return 1
        ch="${line:j:1}"
        if [[ -n $quote && $ch != [\"\\\$\`] && $ch != $'\n' ]]; then
          word+='\'
        fi
        if [[ $ch != $'\n' ]]; then word+="$ch" started=1; fi
        ;;
      \"|\')
        if [[ -z $quote ]]; then quote="$ch" started=1
        elif [[ $quote == "$ch" ]]; then quote=
        else word+="$ch"
        fi
        ;;
      \$|\`) return 1 ;;
      ' '|$'\t'|$'\n'|';'|'|'|'&'|'('|')'|'<'|'>'|'#')
        if [[ -n $quote || ( $ch == '#' && $started == 1 ) ]]; then
          word+="$ch"
        elif [[ $ch == ' ' || $ch == $'\t' ]]; then
          ((started)) && words+=("$word")
          word= break_prefix= started=0
        else
          return 1
        fi
        ;;
      *)
        word+="$ch" started=1
        if [[ -z $quote && $COMP_WORDBREAKS == *"$ch"* ]]; then
          break_prefix="$word"
        fi
        ;;
    esac
  done
  words+=("$word")
}

_rg_value_kind() {
  kind= choices=
  case "$1" in
!CASES!
  esac
}

_rg() {
  local i cur item kind= choices= name rest value prefix= break_prefix=
  local literal=1 last attached
  local -a words=() type_args=()
  COMPREPLY=()
  if ! _rg_completion_words; then
    # Do not evaluate expansions or replay a compound command to get types.
    words=("${COMP_WORDS[@]:0:COMP_CWORD+1}")
    literal=0 break_prefix=
  fi
  last=$((${#words[@]} - 1))
  cur="${words[last]}"

  for ((i = 1; i <= last; i++)); do
    item="${words[i]}"
    if [[ -n $kind ]]; then
      # A pending value can itself look like another flag (or even '--').
      ((i == last)) && break
      value="$item"
    else
      attached=0
      case "$item" in
        --)
          ((i == last)) && break
          return 0
          ;;
        --*)
          name="${item%%=*}"
          _rg_value_kind "$name"
          if [[ $item == *=* ]]; then
            value="${item#*=}" prefix="$name=" attached=1
          elif ((literal && i < last)) && [[ $name == --no-config ]]; then
            type_args+=(--no-config)
          fi
          ;;
        -?*)
          rest="${item:1}"
          while [[ -n $rest ]]; do
            name="-${rest:0:1}" rest="${rest:1}"
            _rg_value_kind "$name"
            if [[ -n $kind ]]; then
              if [[ -n $rest ]]; then
                value="${rest#=}" prefix="${item:0:${#item}-${#value}}"
                attached=1
              fi
              break
            fi
            [[ $name == -[!SHORT_SWITCHES!] ]] || break
          done
          ;;
      esac
      if ((i == last)); then
        if ((attached)) && [[ -n $kind ]]; then
          cur="$value"
        else
          kind= prefix=
        fi
        break
      fi
      prefix=
      ((attached)) || continue
    fi

    if ((literal)) && [[ $name == --type-add || $name == --type-clear ]]; then
      type_args+=("$name=$value")
    fi
    kind=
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
        done < <(printf "%s\n" all; "${COMP_WORDS[0]}" "${type_args[@]}" --type-list)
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
  for i in "${!COMPREPLY[@]}"; do
    item="$prefix${COMPREPLY[i]}"
    COMPREPLY[i]="${item#"$break_prefix"}"
  done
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

    let short_switches: String = FLAGS
        .iter()
        .filter(|flag| flag.is_switch())
        .filter_map(|flag| flag.name_short().map(char::from))
        .chain(['h', 'V'])
        .collect();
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
        cases.push_str(&format!("    {names}) {action} ;;\n"));
    }

    TEMPLATE_FULL
        .replace("!OPTS!", &opts)
        .replace("!CASES!", cases.trim_end())
        .replace("!SHORT_SWITCHES!", &short_switches)
        .trim_start()
        .to_string()
}
