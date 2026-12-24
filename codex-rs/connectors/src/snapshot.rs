use codex_plugin::AppConnectorId;
use codex_plugin::PluginCapabilitySummary;
use indexmap::IndexSet;

/// Distinct connector IDs in plugin declaration order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConnectorSnapshot {
    connector_ids: Vec<AppConnectorId>,
}

impl ConnectorSnapshot {
    /// Adapts the current host plugin summaries to the connector-owned snapshot.
    pub fn from_plugin_capability_summaries(summaries: &[PluginCapabilitySummary]) -> Self {
        let connector_ids = summaries
            .iter()
            .flat_map(|summary| &summary.app_connector_ids)
            .filter_map(|id| crate::canonical_connector_id(&id.0))
            .collect::<IndexSet<_>>()
            .into_iter()
            .map(|id| AppConnectorId(id.to_owned()))
            .collect();
        Self { connector_ids }
    }

    /// Returns the connector IDs in source contribution order.
    pub fn connector_ids(&self) -> &[AppConnectorId] {
        &self.connector_ids
    }
}
