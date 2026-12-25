//! Owns the revision of the tools contributed by extensions.

use crate::session::session::Session;

pub(crate) fn extension_tool_surface_snapshot(
    session: &Session,
) -> codex_extension_api::ToolSurfaceSnapshot {
    let mut snapshot = codex_extension_api::ToolSurfaceSnapshot {
        revision: 0,
        tools: Vec::new(),
    };
    for contributor in session.services.extensions.tool_contributors() {
        let contribution = contributor.surface_snapshot(
            &session.services.session_extension_data,
            &session.services.thread_extension_data,
        );
        snapshot.revision = snapshot
            .revision
            .rotate_left(7)
            .wrapping_add(contribution.revision);
        snapshot.tools.extend(contribution.tools);
    }
    snapshot
}

pub(crate) fn extension_tool_surface_revision(session: &Session) -> u64 {
    session
        .services
        .extensions
        .tool_contributors()
        .iter()
        .fold(0_u64, |revision, contributor| {
            revision
                .rotate_left(7)
                .wrapping_add(contributor.surface_revision(
                    &session.services.session_extension_data,
                    &session.services.thread_extension_data,
                ))
        })
}
