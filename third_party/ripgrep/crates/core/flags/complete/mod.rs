/*!
Modules for generating completions for various shells.
*/

static ENCODINGS: &'static str = include_str!("encodings.sh");

/// Describe both ordinary `--no-*` flags and inverses of negative flags.
fn negation_doc(long: &str) -> String {
    format!("Undo --{long}.")
}

/// Flatten the shared encoding completion list for shells without brace expansion.
fn encoding_names() -> Vec<String> {
    fn expand(word: &str, names: &mut Vec<String>) {
        let Some(open) = word.find('{') else {
            names.push(word.to_string());
            return;
        };
        let mut depth = 0;
        let mut start = open + 1;
        let mut parts = vec![];
        for (i, c) in word.char_indices().skip_while(|&(i, _)| i <= open) {
            match c {
                '{' => depth += 1,
                '}' if depth == 0 => {
                    parts.push(&word[start..i]);
                    for part in parts {
                        expand(
                            &format!("{}{part}{}", &word[..open], &word[i + 1..]),
                            names,
                        );
                    }
                    return;
                }
                '}' => depth -= 1,
                ',' if depth == 0 => {
                    parts.push(&word[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
        }
        unreachable!("unbalanced braces in encodings.sh");
    }

    let mut names = vec![];
    for word in ENCODINGS
        .lines()
        .filter(|line| !line.starts_with('#'))
        .flat_map(str::split_ascii_whitespace)
    {
        expand(word, &mut names);
    }
    names
}

/// Recognize options that consume the *next* word, including aliases and
/// short switch clusters. Attached values and negations never consume it.
/// Flag names contain only letters, digits and hyphens; short flags appear
/// inside character classes. Keep this expression portable across shells.
fn separate_value_pattern() -> String {
    use crate::flags::defs::FLAGS;

    let mut switches = String::new();
    let mut values = String::new();
    let mut long = vec![];
    for flag in FLAGS.iter() {
        if let Some(short) = flag.name_short() {
            if flag.is_switch() {
                switches.push(char::from(short));
            } else {
                values.push(char::from(short));
            }
        }
        if !flag.is_switch() {
            long.push(flag.name_long());
            long.extend_from_slice(flag.aliases());
        }
    }
    format!("^(--({})|-[{switches}]*[{values}])$", long.join("|"))
}

pub(super) mod bash;
pub(super) mod fish;
pub(super) mod nushell;
pub(super) mod powershell;
pub(super) mod zsh;
