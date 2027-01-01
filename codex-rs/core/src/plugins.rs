//! What the model is told about plugins that the user's message names.

mod injection;
mod mentions;
mod render;

pub(crate) use codex_plugin::PluginCapabilitySummary;

pub(crate) use injection::build_plugin_injections;
pub(crate) use mentions::MentionedPlugins;
pub(crate) use mentions::collect_explicit_plugin_mentions;
