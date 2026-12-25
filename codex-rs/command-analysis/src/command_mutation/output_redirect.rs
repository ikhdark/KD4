//! Owns detection of shell output redirection.

#[derive(Clone, Copy)]
pub(super) enum RedirectSyntax {
    PowerShell,
    Cmd,
    Posix,
}

pub(super) fn has_shell_output_redirect(script: &str, syntax: RedirectSyntax) -> bool {
    tokens_contain_redirect(&shell_filter_tokens(script), syntax)
}

pub(super) fn shell_filter_tokens(command: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    for ch in command.chars() {
        match quote {
            Some(q) if ch == q => {
                quote = None;
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            Some(_) => current.push(ch),
            None if matches!(ch, '\'' | '"') => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
                quote = Some(ch);
            }
            None if ch.is_whitespace() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            None => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// True when `tokens` contain a shell output-redirection operator.
///
/// A redirect is an operator that *begins* a token: `> file`, `>file`, `>>file`,
/// `2>err`, `&>both`. A `>` in the interior of a token is not a redirect — it is a
/// comparison or arrow inside argument data (`if i > 3`, `a->b`). Matching on the
/// operator's position, rather than scanning the raw joined command for any `>`
/// character, keeps real redirects (which always write) while leaving such data
/// alone. `shell_filter_tokens` splits on unquoted whitespace, so a `>` preceded
/// by non-space text lands mid-token and is correctly ignored.
fn tokens_contain_redirect(tokens: &[String], syntax: RedirectSyntax) -> bool {
    tokens.iter().any(|token| {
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
        // Strip a leading stream descriptor (e.g. `1`, `2`, `&`) so `2>`/`&>` match.
        let rest = token.trim_start_matches(|ch: char| ch.is_ascii_digit() || ch == '&');
        // Only a token that STARTS with the operator is a redirect; this covers both
        // the spaced (`> out.txt`) and attached (`>out.txt`) forms.
        rest.starts_with('>')
    })
}
