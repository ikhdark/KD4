//! Owns workspace admission of plugin capabilities.

/// Live workspace admission for plugin capabilities retained in runtime snapshots.
#[derive(Debug, Clone, Copy)]
pub struct WorkspacePluginPolicy {
    pub enabled: bool,
    pub revision: u64,
}
