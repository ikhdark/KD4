//! Owns which HTML documents are shown as text instead of markup.

use crate::tools::context::ToolInvocation;

/// HTML documents outside the selected environment's working directory and the
/// workspace roots, such as attached reports.
pub(in crate::tools::handlers::read_file) fn html_outside_workspace(invocation: &ToolInvocation, environment_id: &str, path: &str) -> bool {
    let path = std::path::Path::new(path);
    let within = |root: &std::path::Path| {
        let mut components = path.components();
        root.components().all(|root| {
            components.next().is_some_and(|component| {
                // Windows names one file in any ASCII case.
                component == root
                    || cfg!(windows) && component.as_os_str().eq_ignore_ascii_case(root.as_os_str())
            })
        })
    };
    let Some(cwd) = invocation
        .step_context
        .environments
        .primary()
        .filter(|environment| environment.environment_id == environment_id)
        .map(crate::session::turn_context::TurnEnvironment::native_cwd)
    else {
        return false;
    };
    path.extension()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm")
        })
        && !within(cwd.as_path())
        && !invocation
            .step_context
            .turn
            .effective_workspace_roots()
            .iter()
            .any(|root| within(root.as_path()))
}
