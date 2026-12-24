use std::collections::HashSet;

use crate::AppInfo;
use crate::canonical_connector_id;
use crate::metadata::connector_install_url;
use crate::metadata::sort_connectors_by_accessibility_and_name;

pub fn merge_plugin_connectors<I>(connectors: Vec<AppInfo>, plugin_app_ids: I) -> Vec<AppInfo>
where
    I: IntoIterator<Item = String>,
{
    let mut connector_ids = HashSet::new();
    let mut merged = connectors
        .into_iter()
        .filter_map(canonicalize_connector)
        .filter(|connector| connector_ids.insert(connector.id.clone()))
        .collect::<Vec<_>>();

    for connector_id in plugin_app_ids {
        let Some(canonical_id) = canonical_connector_id(&connector_id) else {
            continue;
        };
        // Existing directory rows and earlier canonical aliases win without
        // constructing a placeholder name or install URL that will be dropped.
        if connector_ids.contains(canonical_id) {
            continue;
        }
        if let Some(connector) = plugin_connector_to_app_info(connector_id) {
            connector_ids.insert(connector.id.clone());
            merged.push(connector);
        }
    }

    sort_connectors_by_accessibility_and_name(&mut merged);
    merged
}

/// Creates a metadata-only placeholder for a nonempty canonical connector ID.
fn plugin_connector_to_app_info(connector_id: String) -> Option<AppInfo> {
    let connector_id = canonical_connector_id(&connector_id)?.to_string();
    // Keep the ID as the placeholder name until directory metadata is available.
    let install_url = connector_install_url(&connector_id, &connector_id);
    Some(AppInfo {
        name: connector_id.clone(),
        id: connector_id,
        description: None,
        logo_url: None,
        logo_url_dark: None,
        icon_assets: None,
        icon_dark_assets: None,
        distribution_channel: None,
        branding: None,
        app_metadata: None,
        labels: None,
        install_url: Some(install_url),
        is_accessible: false,
        is_enabled: true,
        plugin_display_names: Vec::new(),
    })
}

fn has_generated_install_url(connector: &AppInfo) -> bool {
    connector.install_url.as_ref().is_some_and(|url| {
        *url == connector_install_url(&connector.name, &connector.id)
    })
}

pub(crate) fn canonicalize_connector(mut connector: AppInfo) -> Option<AppInfo> {
    let id = canonical_connector_id(&connector.id)?;
    if id != connector.id {
        let id = id.to_string();
        let generated_install_url = has_generated_install_url(&connector);
        if connector.name == connector.id {
            connector.name = id.clone();
        }
        connector.id = id;
        if generated_install_url {
            connector.install_url = Some(connector_install_url(&connector.name, &connector.id));
        }
    }
    Some(connector)
}
