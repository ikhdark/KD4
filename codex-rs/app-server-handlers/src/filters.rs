use codex_app_server_protocol_types::ThreadSourceKind;
use codex_core::INTERACTIVE_SESSION_SOURCES;
use codex_protocol::protocol::SessionSource as CoreSessionSource;
use codex_protocol::protocol::SubAgentSource as CoreSubAgentSource;

pub(crate) fn compute_source_filters(
    source_kinds: Option<Vec<ThreadSourceKind>>,
) -> (Vec<CoreSessionSource>, Option<Vec<ThreadSourceKind>>) {
    let Some(source_kinds) = source_kinds.filter(|kinds| !kinds.is_empty()) else {
        return (INTERACTIVE_SESSION_SOURCES.to_vec(), None);
    };

    // Only push down the full disjunction. Custom and subagent kinds need variant
    // matching, and legacy rows without a source can match Unknown.
    let allowed_sources = source_kinds
        .iter()
        .map(|kind| match kind {
            ThreadSourceKind::Cli => Some(CoreSessionSource::Cli),
            ThreadSourceKind::VsCode => Some(CoreSessionSource::VSCode),
            ThreadSourceKind::Exec => Some(CoreSessionSource::Exec),
            ThreadSourceKind::AppServer => Some(CoreSessionSource::Mcp),
            ThreadSourceKind::Custom
            | ThreadSourceKind::SubAgent
            | ThreadSourceKind::SubAgentCompact
            | ThreadSourceKind::SubAgentThreadSpawn
            | ThreadSourceKind::SubAgentOther
            | ThreadSourceKind::Unknown => None,
        })
        .collect::<Option<Vec<_>>>();
    match allowed_sources {
        Some(sources) => (sources, None),
        None => (Vec::new(), Some(source_kinds)),
    }
}

/// Spawn nickname and role overlays affect presentation, never the source kind.
pub(crate) fn source_kind_matches(
    source: &CoreSessionSource,
    filter: Option<&[ThreadSourceKind]>,
) -> bool {
    let Some(filter) = filter else {
        return true;
    };
    filter.iter().any(|kind| match kind {
        ThreadSourceKind::Cli => matches!(source, CoreSessionSource::Cli),
        ThreadSourceKind::VsCode => matches!(source, CoreSessionSource::VSCode),
        ThreadSourceKind::Exec => matches!(source, CoreSessionSource::Exec),
        ThreadSourceKind::AppServer => matches!(source, CoreSessionSource::Mcp),
        ThreadSourceKind::Custom => matches!(source, CoreSessionSource::Custom(_)),
        ThreadSourceKind::SubAgent => matches!(source, CoreSessionSource::SubAgent(_)),
        ThreadSourceKind::SubAgentCompact => {
            matches!(
                source,
                CoreSessionSource::SubAgent(CoreSubAgentSource::Compact)
            )
        }
        ThreadSourceKind::SubAgentThreadSpawn => matches!(
            source,
            CoreSessionSource::SubAgent(CoreSubAgentSource::ThreadSpawn { .. })
        ),
        ThreadSourceKind::SubAgentOther => matches!(
            source,
            CoreSessionSource::SubAgent(CoreSubAgentSource::Other(_))
        ),
        ThreadSourceKind::Unknown => matches!(source, CoreSessionSource::Unknown),
    })
}

