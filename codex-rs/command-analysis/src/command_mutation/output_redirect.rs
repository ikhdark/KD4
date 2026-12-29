//! Owns detection of shell output redirection.

#[derive(Clone, Copy)]
pub(super) enum RedirectSyntax {
    PowerShell,
    Cmd,
    Posix,
}

pub(super) fn has_shell_output_redirect(script: &str, syntax: RedirectSyntax) -> bool {
    let powershell = matches!(syntax, RedirectSyntax::PowerShell);
    shell_tokens(script, powershell).any(|token| is_redirect(script, token, syntax))
}

pub(super) fn shell_filter_tokens(command: &str) -> Vec<String> {
    shell_tokens(command, false).map(str::to_owned).collect()
}

// Keep slices into the source: a quoted filename and a bare variable can
// otherwise become identical after splitting. Source hints retain their
// original whitespace and quote boundaries, regardless of shell.
fn shell_tokens(command: &str, powershell: bool) -> impl Iterator<Item = &str> {
    let mut quote = None;
    let mut after_redirect = false;
    command
        .split(move |ch: char| {
            let stream_merge = after_redirect && ch == '&';
            after_redirect = ch == '>';
            match quote {
                Some(q) if ch == q => quote = None,
                Some(_) => return false,
                None if matches!(ch, '\'' | '"') => quote = Some(ch),
                None => {
                    return ch.is_whitespace()
                        || (powershell && !stream_merge && powershell_separator(ch));
                }
            }
            true
        })
        .filter(|word| !word.is_empty())
}

fn powershell_separator(ch: char) -> bool {
    matches!(ch, ';' | '|' | '&' | '(' | ')' | '{' | '}')
}

fn powershell_null_target(script: &str, operator: &str) -> bool {
    let Some(range) = script.substr_range(operator) else {
        return false;
    };
    // Read through the original delimiters so > '$null', >$null'ext' and
    // >"$null" cannot be mistaken for a discard.
    let target = &script[range.start + 1..];
    target
        .strip_prefix('>')
        .unwrap_or(target)
        .trim_start_matches([' ', '\t'])
        .split(|ch: char| ch.is_whitespace() || powershell_separator(ch))
        .next()
        .is_some_and(|word| word.eq_ignore_ascii_case("$null"))
}

/// A redirect starts a token. An interior '>' may be argument data (a->b).
fn is_redirect(script: &str, token: &str, syntax: RedirectSyntax) -> bool {
    // Stream duplication alone names no file. Keep inspecting other tokens
    // and never promote an opaque script to a proven read-only operation.
    let operator = token.trim_end_matches([';', '|', ')']);
    if let Some((from, to)) = operator.split_once(">&") {
        let descriptor = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        let stream_only = match syntax {
            RedirectSyntax::PowerShell => {
                matches!(from, "2" | "3" | "4" | "5" | "6" | "*") && to == "1"
            }
            RedirectSyntax::Cmd => (from.is_empty() || descriptor(from) && from.len() == 1)
                && descriptor(to) && to.len() == 1,
            RedirectSyntax::Posix => (from.is_empty() || descriptor(from))
                && (descriptor(to) || to == "-"),
        };
        if stream_only {
            return false;
        }
    }
    if matches!(syntax, RedirectSyntax::PowerShell)
        && let Some((stream, _)) = token.split_once('>')
        && matches!(stream, "" | "1" | "2" | "3" | "4" | "5" | "6" | "*")
    {
        return !powershell_null_target(script, &token[stream.len()..]);
    }
    token
        .trim_start_matches(|ch: char| ch.is_ascii_digit() || ch == '&')
        .starts_with('>')
}
