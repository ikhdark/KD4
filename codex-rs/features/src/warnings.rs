//! Owns the warning about feature settings that this build does not know.

use crate::MULTI_AGENT_V2_CONFIG_KEY;
use crate::feature_for_key;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::WarningEvent;
use toml::Table;

/// Where the user can change a feature setting.
pub enum FeatureOrigin {
    /// The user's own config file.
    UserConfig,
    /// Another layer, as a reader knows it.
    Layer(String),
    /// Nowhere: the client sends it with its requests.
    Client,
}

/// Names each unknown key with the place to change it. The caller holds the config layers and
/// resolves the origins, because `codex-config` depends on this crate.
pub fn unknown_features_warning(
    effective_features: Option<&Table>,
    config_path: &str,
    origin_of: impl Fn(&str) -> FeatureOrigin,
) -> Option<Event> {
    let mut keys = effective_features?
        .keys()
        .filter(|key| key.as_str() != MULTI_AGENT_V2_CONFIG_KEY && feature_for_key(key).is_none())
        .filter_map(|key| match origin_of(key) {
            FeatureOrigin::UserConfig => Some(format!("{key} (from {config_path})")),
            FeatureOrigin::Layer(layer) => Some(format!("{key} (from {layer})")),
            FeatureOrigin::Client => None,
        })
        .collect::<Vec<_>>();
    if keys.is_empty() {
        return None;
    }
    keys.sort();
    Some(Event {
        id: String::new(),
        msg: EventMsg::Warning(WarningEvent {
            message: format!(
                "Unknown feature settings, which have no effect in this build: {}.", keys.join(", "),
            ),
        }),
    })
}
