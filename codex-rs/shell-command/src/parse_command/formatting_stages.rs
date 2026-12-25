//! Owns which pipeline stages only format output.

use crate::command_safety::is_safe_command::is_valid_sed_n_arg;
use crate::parse_command::read_operands::head_tail_operands;

/// Return true if this looks like a small formatting helper in a pipeline.
/// Examples include `head -n 40`, `tail -n +10`, `wc -l`, and narrowly allowlisted
/// `sort`/`tee`/`awk`/`sed` forms.
/// We try to keep variants that clearly include a file path (e.g. `tail -n 30 file`).
fn is_small_formatting_command(tokens: &[String]) -> bool {
    if tokens.is_empty() {
        return false;
    }
    let cmd = tokens[0].as_str();
    match cmd {
        "tr" | "yes" | "printf" => true,
        // File operands on these utilities would describe another input, not
        // merely reformat the preceding stage's stream.
        "cut" | "column" => tokens.len() == 1,
        "nl" => tokens
            .iter()
            .skip(1)
            .all(|arg| matches!(arg.as_str(), "-ba" | "-bt" | "-bn")),
        "wc" => tokens
            .iter()
            .skip(1)
            .all(|arg| matches!(arg.as_str(), "-l" | "-w" | "-c" | "-m" | "-L")),
        "uniq" => tokens
            .iter()
            .skip(1)
            .all(|arg| matches!(arg.as_str(), "-c" | "-d" | "-u" | "-i" | "-z")),
        "sort" => is_small_sort_formatter(tokens),
        "tee" => is_small_tee_formatter(tokens),
        "xargs" => tokens.len() == 1,
        "awk" => is_small_awk_formatter(tokens),
        "head" | "tail" => head_tail_operands(cmd, &tokens[1..])
            .is_some_and(|(operands, follows)| !follows && (operands.is_empty() || operands == ["-"])),
        "sed" => is_small_sed_formatter(tokens),
        _ => false,
    }
}

fn is_small_sort_formatter(tokens: &[String]) -> bool {
    tokens.iter().skip(1).all(|token| match token.as_str() {
        "--dictionary-order"
        | "--fold-case"
        | "--general-numeric-sort"
        | "--human-numeric-sort"
        | "--ignore-leading-blanks"
        | "--ignore-nonprinting"
        | "--month-sort"
        | "--numeric-sort"
        | "--random-sort"
        | "--reverse"
        | "--stable"
        | "--unique"
        | "--version-sort"
        | "--zero-terminated" => true,
        short if short.starts_with('-') && !short.starts_with("--") => {
            short.chars().skip(1).all(|flag| {
                matches!(
                    flag,
                    'b' | 'd'
                        | 'f'
                        | 'g'
                        | 'h'
                        | 'i'
                        | 'M'
                        | 'n'
                        | 'R'
                        | 'r'
                        | 's'
                        | 'u'
                        | 'V'
                        | 'z'
                )
            })
        }
        _ => false,
    })
}

fn is_small_tee_formatter(tokens: &[String]) -> bool {
    tokens.iter().skip(1).all(|token| {
        matches!(
            token.as_str(),
            "-i" | "-p" | "--ignore-interrupts" | "--output-error"
        ) || token.starts_with("--output-error=")
    })
}

pub(super) fn is_small_awk_formatter(tokens: &[String]) -> bool {
    let [_, program] = tokens else {
        return false;
    };
    let compact: String = program.chars().filter(|ch| !ch.is_whitespace()).collect();
    if compact == "{print}" {
        return true;
    }
    compact
        .strip_prefix("{print$")
        .and_then(|rest| rest.strip_suffix('}'))
        .is_some_and(|field| !field.is_empty() && field.chars().all(|ch| ch.is_ascii_digit()))
}

pub(super) fn is_small_sed_formatter(tokens: &[String]) -> bool {
    match tokens {
        [_] => true,
        [_, flag] if flag == "-n" => true,
        [_, flag, script] if flag == "-n" => is_valid_sed_n_arg(Some(script)),
        [_, first, second, script]
            if matches!(first.as_str(), "-n" | "-e")
                && matches!(second.as_str(), "-n" | "-e")
                && first != second =>
        {
            is_valid_sed_n_arg(Some(script))
        }
        _ => false,
    }
}

pub(in crate::parse_command) fn drop_small_formatting_commands(
    commands: Vec<Vec<String>>,
    operators: &[String],
) -> Vec<Vec<String>> {
    commands
        .into_iter()
        .enumerate()
        .filter_map(|(index, tokens)| {
            let in_pipeline = operators.get(index).is_some_and(|op| op == "|")
                || index
                    .checked_sub(1)
                    .and_then(|i| operators.get(i))
                    .is_some_and(|op| op == "|");
            (!in_pipeline || !is_small_formatting_command(&tokens)).then_some(tokens)
        })
        .collect()
}
