//! Owns correcting single words of a command that could not run as written, so that it starts
//! as it was meant: a misspelled flag, and Bash brace lists in PowerShell.
//! The corrected command passes every later check like one that was sent in this form.

use super::CommandPreflightOutcome;
use super::issue::CommandPreflightIssue;
use super::issue::CommandPreflightIssueCode;
use super::issue::CommandPreflightRetry;
use super::issue::truncate;
use super::lints::preflight_command_issues;
use crate::command_shape::CommandInvocation;

/// The command with the corrected words, if each of them occurs once and nothing else is wrong.
pub(super) fn corrected(
    issue: &CommandPreflightIssue,
    invocation: &CommandInvocation,
    command: &[String],
) -> Option<CommandPreflightOutcome> {
    let (what, words) = match issue.code {
        CommandPreflightIssueCode::KnownFlagTypo => {
            let Some(CommandPreflightRetry::Argv { args, .. }) = &issue.retry else { return None };
            let (wrong, right) = issue.rejected.iter().skip(1).zip(args).find(|(wrong, right)| wrong != right)?;
            ("a misspelled flag", vec![(wrong.clone(), right.clone())])
        }
        CommandPreflightIssueCode::PowerShellSyntax => (
            "Bash braces, which PowerShell does not expand",
            codex_shell_command::powershell_brace_lists(command)?,
        ),
        _ => return None,
    };
    let (mut repaired, mut checked) = (invocation.clone(), command.to_vec());
    for (wrong, right) in &words {
        match &mut repaired {
            CommandInvocation::Script(script) | CommandInvocation::PowerShellScript(script) => {
                *script = replace_word(script, wrong, right)?;
                let source = checked.iter().rposition(|arg| arg.contains(wrong.as_str()))?;
                checked[source] = replace_word(&checked[source], wrong, right)?;
            }
            CommandInvocation::Argv { args, .. } => {
                let mut found = args.iter_mut().filter(|arg| *arg == wrong);
                *found.next()? = right.clone();
                if found.next().is_some() || issue.rejected != command {
                    return None;
                }
                *checked.iter_mut().skip(1).find(|arg| *arg == wrong)? = right.clone();
            }
        }
    }
    preflight_command_issues(&checked, Some(&mut Vec::new())).ok()?;
    Some(CommandPreflightOutcome {
        repair_notice: Some(format!(
            "Command preflight corrected {what}, before execution.\nOriginal: {}\nExecuted: {}",
            truncate(&invocation.display_command()),
            truncate(&repaired.display_command()),
        )),
        invocation: repaired,
        advisory: None,
    })
}

/// A word that occurs twice could stand in a string or a comment.
fn replace_word(text: &str, wrong: &str, right: &str) -> Option<String> {
    (text.matches(wrong).count() == 1).then(|| text.replacen(wrong, right, 1))
}
