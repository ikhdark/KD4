//! Owns which HTML documents are shown as text instead of markup.

use codex_tool_artifacts::ReadToolOutputResult;

use crate::tools::context::ToolInvocation;

use super::html_text;

/// HTML documents outside the working directory and the workspace roots, such
/// as attached reports.
pub(in crate::tools::handlers::read_file) fn html_outside_workspace(invocation: &ToolInvocation, path: &str) -> bool {
    let path = std::path::Path::new(path);
    let within = |root: &std::path::Path| {
        let mut components = path.components();
        root.components().all(|root| {
            components.next().is_some_and(|component| {
                // Windows names one file in any ASCII case.
                component.as_os_str().eq_ignore_ascii_case(root.as_os_str())
            })
        })
    };
    let Some(cwd) = invocation
        .step_context
        .environments
        .primary()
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

/// Size in bytes of the document that a rendered text replaced.
pub(super) struct RenderedFrom(usize);

pub(super) fn render_as_text(contents: &mut String) -> Option<RenderedFrom> {
    let text = html_text::render(contents);
    // Mostly-text pages read as well exact.
    if text.trim().is_empty() || text.len().saturating_mul(10) > contents.len().saturating_mul(9) {
        return None;
    }
    let rendered_from = RenderedFrom(contents.len());
    *contents = text;
    Some(rendered_from)
}

pub(super) fn note_rendered_text(result: &mut ReadToolOutputResult, rendered_from: Option<&RenderedFrom>) {
    if let Some(RenderedFrom(source_bytes)) = rendered_from
        && let Some(first) = result.results.first_mut()
    {
        let note = format!(
            "Rendered as text from {source_bytes} bytes of HTML outside the workspace: markup, scripts and styles removed. Lines, ranges, source_sha256 and recovery describe this text; read_file selectors return exact markup."
        );
        first.message = Some(match first.message.take() {
            Some(message) => format!("{note} {message}"),
            None => note,
        });
    }
}
