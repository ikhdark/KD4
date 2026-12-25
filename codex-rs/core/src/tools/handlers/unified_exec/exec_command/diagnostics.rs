//! The advisory attached to a finished command, plus the two one-call adapters analysis_failure and finalize_sandbox_denial_artifact.

use crate::tools::context::ExecCommandToolOutput;
use codex_command_analysis::command_shape::CommandInvocation;
use codex_command_analysis::command_shape::powershell_script_failure_advisory;
pub(super) use crate::tools::handlers::unified_exec::exec_command::launch_failure::analysis_failure;

pub(super) fn attach_command_failure_advisory(
    response: &mut ExecCommandToolOutput,
    invocation: &CommandInvocation,
) {
    if response.process_id.is_some() {
        return;
    }

    let advisory = match invocation {
        CommandInvocation::Argv { program, args } => match response.exit_code {
            Some(1) if std::path::Path::new(program)
                .file_stem()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case("rustc")) =>
            {
                let output = String::from_utf8_lossy(&response.raw_output);
                if output.lines().any(|line| line.starts_with("error[E0514]:")) {
                    Some(
                        "Rust compiler mismatch: compare rustc -Vv in the Cargo workspace and the launch directory. Use the same installed toolchain as the producer (rustc +<toolchain>); do not clean shared artifacts.",
                    )
                } else if output.lines().any(|line| line.starts_with("error[E0463]:"))
                    && args.iter().any(|arg| arg.starts_with("--extern") || arg.starts_with('@'))
                {
                    Some(
                        "Check --extern and any @response file against the same Cargo build. Use matching crate artifacts and include transitive dependency directories (-Ldependency), including proc-macro DLLs. A top-level rlib alone may not resolve.",
                    )
                } else {
                    None
                }
            }
            Some(128) if args.iter().any(|arg| arg.starts_with("-L")) => {
                let argv = invocation.to_direct_argv().unwrap_or_default();
                let log = codex_shell_command::is_dangerous_command::find_git_subcommand(
                    &argv, &["log"],
                );
                log.and_then(|_| {
                    String::from_utf8_lossy(&response.raw_output)
                        .lines()
                        .find_map(git_line_history_advisory)
                })
            }
            _ => None,
        },
        CommandInvocation::Script(_) | CommandInvocation::PowerShellScript(_) => {
            powershell_script_failure_advisory(
                true,
                response.exit_code,
                invocation.is_powershell_script(),
                &String::from_utf8_lossy(&response.raw_output),
            )
        }
    };
    if let Some(advisory) = advisory {
        super::super::append_notice(&mut response.repair_notice, "\n\n", advisory);
    }
}

fn git_line_history_advisory(line: &str) -> Option<&'static str> {
    let reason = line.strip_prefix("fatal: ")?;
    if reason.starts_with("file ") && reason.contains(" has only ") {
        Some(
            "git log -L uses line numbers at the starting commit (default HEAD), not the working tree. In the same checkout, map the requested range with git diff --no-ext-diff --no-textconv -U0 <commit> -- <path>. Use the old hunk coordinates for replacements; added lines have no prior history. Do not clamp to EOF.",
        )
    } else if reason.starts_with("There is no path ") && reason.ends_with(" in the commit") {
        Some(
            "git log -L needs a path present in the starting commit (default HEAD). Verify the checkout and path. For moved or split code, use git grep -n -F -e <symbol> <commit> -- <scope> to find the predecessor. Use only verified committed paths and lines.",
        )
    } else if reason.starts_with("-L parameter ") && reason.ends_with(": No match") {
        Some(
            "git log -L searches the starting commit (default HEAD), not local edits. Locate the intended code with git grep -n -F -e <literal> <commit> -- <path> and use its verified numeric range instead of guessing another regex.",
        )
    } else if reason.starts_with("-L argument not 'start,end:file' or ':funcname:file':") {
        Some(
            "git log -L does not accept $ as the end line or /regex/+offset as the start. Locate the lines in the starting commit (default HEAD) with git grep -n -F -e <literal> <commit> -- <path>. Pass the verified numeric range and path as one argument after -L (start,end:path).",
        )
    } else {
        None
    }
}
