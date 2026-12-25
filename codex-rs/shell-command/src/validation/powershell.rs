//! Owns validation intent inside a PowerShell script.

use super::ValidationClassification;
use super::classify_argv_at_depth;
use super::classify_argv_with_runners;
use super::classify_simple_script;
use super::combine_validation_classifications;
use super::literal_cargo_argv;
use super::runner::RepositoryRunner;

pub fn classify_powershell_script_with_runners(
    script: &str,
    runners: &[RepositoryRunner],
) -> ValidationClassification {
    // Preserve control-flow information before the PowerShell parser flattens
    // pipelines and command chains into argv leaves.
    let simple = classify_simple_script(script, 0, runners, true);
    if matches!(
        simple,
        ValidationClassification::Validation {
            exit_code_is_authoritative: true,
            ..
        }
    ) {
        return simple;
    }
    let executable = crate::PowershellAnalysisScope::selected_executable();
    let Some(analysis) = crate::command_safety::try_parse_powershell_ast_analysis(&executable, script)
    else {
        return if script.contains(['<', '>']) {
            classify_powershell_redirection_candidates(&executable, script, 0, runners)
        } else {
            simple
        };
    };
    // For a single literal Cargo invocation under modern PowerShell argv
    // semantics, an unquoted Windows path is data. Like the literal path,
    // the final native command's success/failure determines command success;
    // this does not assert its exact numeric exit code or prove execution.
    if let Some(candidate) = analysis.direct_argv.as_ref()
        && let Some((program, args)) = literal_cargo_argv(&candidate.argv)
    {
        return classify_argv_with_runners(program, args, runners);
    }
    if analysis.commands.is_empty() {
        return simple;
    }
    let combined =
        combine_validation_classifications(analysis.commands.into_iter().filter_map(|argv| {
            let mut arguments = argv.into_iter();
            let program = arguments.next()?;
            Some(classify_argv_with_runners(
                &program,
                &arguments.collect::<Vec<_>>(),
                runners,
            ))
        }));
    // The flattened fallback discards exit guards and control-flow lineage.
    // Without the singleton proof it recovers intent, not exit authority.
    combined.without_exit_authority()
}

pub(super) fn classify_powershell_redirection_candidates(
    executable: &str,
    script: &str,
    depth: usize,
    runners: &[RepositoryRunner],
) -> ValidationClassification {
    // The exact parser rejects redirection, but the AST-based fallback
    // separates command elements from redirection targets. Its argv prefixes
    // are intent only: they can be incomplete or from unexecuted branches.
    let possible = crate::command_safety::possible_powershell_ast_commands(executable, script);
    let mut classification = combine_validation_classifications(
        possible.commands.iter().filter_map(|argv| {
            let (program, args) = argv.split_first()?;
            Some(classify_argv_at_depth(program, args, depth + 1, runners))
        }),
    );
    if let ValidationClassification::Validation {
        has_unclassified_targets,
        exit_code_is_authoritative,
        ..
    } = &mut classification {
        *has_unclassified_targets = true;
        *exit_code_is_authoritative = false;
        classification
    } else {
        ValidationClassification::Opaque
    }
}
