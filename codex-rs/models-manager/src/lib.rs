pub(crate) mod cache;
mod catalog;
pub mod manager;
pub mod model_info;
mod prompt_resolver;

#[derive(Debug, Clone, Default)]
pub struct ModelsManagerConfig {
    pub tool_output_token_limit: Option<usize>,
    pub base_instructions: Option<String>,
    pub personality_enabled: bool,
}

// The workspace uses 0.0.0 for local source builds, not as a protocol capability
// version. The /models endpoint filters individual models by client_version:
// 0.0.0 omits Sol 6/Luna 6, and 0.158.0 omits Sol 6.1. Inference rejects those
// models for a 0.0.0 client identity the same way. The filter is stricter than
// the catalog's minimal_client_version: gpt-6.3-astra declares 0.177.0 but is
// listed only from 0.177.1. Advertise the released rust-v0.177.3 baseline,
// verified against the live service, without changing executable versions.
const SOURCE_BUILD_MODELS_CLIENT_VERSION: &str = "0.177.3";

/// Whole client version used consistently for model discovery and cache eligibility.
/// Source builds use the supported catalog baseline instead of the 0.0.0 placeholder.
pub fn client_version_to_whole() -> String {
    model_catalog_client_version(env!("CARGO_PKG_VERSION"))
}

/// Baseline to advertise in place of the 0.0.0 source-build placeholder.
/// Release versions, including prereleases, are advertised unchanged.
pub fn source_build_client_version(version: &str) -> Option<&'static str> {
    (whole_version(version) == "0.0.0").then_some(SOURCE_BUILD_MODELS_CLIENT_VERSION)
}

fn whole_version(version: &str) -> &str {
    version
        .split_once(['-', '+'])
        .map_or(version, |(whole, _)| whole)
}

fn model_catalog_client_version(package_version: &str) -> String {
    let whole = whole_version(package_version);
    source_build_client_version(whole)
        .unwrap_or(whole)
        .to_string()
}

