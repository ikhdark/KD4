use codex_app_server_protocol_types::ConnectorMetadata as ApiConnectorMetadata;
use codex_connectors::AppInfo;

/// Projects directory metadata into the narrower `app/read` response shape.
pub(crate) fn connector_metadata_to_api(app: AppInfo) -> ApiConnectorMetadata {
    let AppInfo {
        id,
        name,
        description,
        logo_url,
        logo_url_dark,
        distribution_channel,
        install_url,
        plugin_display_names,
        ..
    } = app;
    ApiConnectorMetadata {
        id,
        name,
        description,
        icon_url: logo_url,
        icon_url_dark: logo_url_dark,
        distribution_channel,
        install_url,
        plugin_display_names,
    }
}
