//! Owns policy traversal of a cmd script.

use crate::validation::RepositoryRunner;
use super::policy_argv;
use super::super::ValidationPolicyClassification;
use super::super::combine_policy_classifications;

// Apply the same outer quoting before checking for cwd-changing siblings
// and classifying the command sequence.
pub(in crate::validation::policy) fn cmd_script_body(script: &str) -> &str {
    let script = script.trim();
    if script.starts_with('"') && script.ends_with('"') && script.matches('"').count() == 2 {
        &script[1..script.len() - 1]
    } else {
        script
    }
}

/// Decode a literal CMD sequence. Partially resolved commands can establish
/// refusals only: redirection, groups and expansion are not launch authority.
pub(in crate::validation::policy) fn policy_cmd_script(
    script: &str,
    runners: &[RepositoryRunner],
    depth: usize,
    leaves: &mut Vec<Vec<String>>,
) -> ValidationPolicyClassification {
    use ValidationPolicyClassification as Policy;
    let script = cmd_script_body(script);
    let mut partial = false;
    let mut quoted = false;
    let mut skip_arguments = false;
    let mut word = String::new();
    let mut argv = Vec::new();
    let mut commands = Vec::new();
    let mut chars = script.chars().peekable();
    while let Some(character) = chars.next() {
        if character == '"' {
            quoted = !quoted;
            continue;
        }
        if !quoted && character == '^' {
            partial = true;
            if let Some(escaped) = chars.next() && !skip_arguments { word.push(escaped); }
            continue;
        }
        if matches!(character, '%' | '!') {
            partial = true;
            word.clear();
            skip_arguments = true;
        } else if !quoted && matches!(character, '&' | '|' | '(' | ')' | '\r' | '\n') {
            partial |= matches!(character, '(' | ')');
            if !word.is_empty() { argv.push(std::mem::take(&mut word)); }
            if !argv.is_empty() { commands.push(std::mem::take(&mut argv)); }
            skip_arguments = false;
        } else if !skip_arguments {
            if !quoted && character.is_whitespace() {
                if !word.is_empty() { argv.push(std::mem::take(&mut word)); }
            } else if !quoted && matches!(character, '<' | '>') {
                partial = true;
                // A trailing fd selector belongs to redirection, not argv.
                if !word.is_empty() && !word.bytes().all(|byte| byte.is_ascii_digit()) {
                    argv.push(std::mem::take(&mut word));
                }
                word.clear();
                chars.next_if_eq(&character);
                skip_arguments = crate::cmd_lexer::skip_cmd_redirection_target(&mut chars).is_none();
            } else {
                word.push(character);
            }
        }
    }
    partial |= quoted;
    if !word.is_empty() && !quoted { argv.push(word); }
    if !argv.is_empty() { commands.push(argv); }
    let policy = combine_policy_classifications(commands.iter().filter_map(|argv| {
        let (program, args) = argv.split_first()?;
        let program = program.trim_start_matches('@');
        if let Some(body) = crate::cmd_lexer::conditional_body(program, args) {
            return Some(body.split_first().map_or(
                Policy::Opaque, |(program, args)| {
                    policy_argv(program, args, &[], depth + 1, leaves).refusal_only()
                }));
        }
        if program.eq_ignore_ascii_case("for") || program.eq_ignore_ascii_case("if") {
            return Some(Policy::Opaque);
        }
        if program.eq_ignore_ascii_case("call") {
            return Some(args.split_first().map_or(Policy::Opaque, |(program, args)| {
                policy_argv(program, args, &[], depth + 1, leaves)
            }));
        }
        Some(policy_argv(program, args, if partial { &[] } else { runners }, depth + 1, leaves))
    }));
    if partial { policy.refusal_only() } else { policy }
}
