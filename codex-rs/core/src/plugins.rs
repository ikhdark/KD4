mod injection;
mod mentions;
mod render;

pub(crate) use codex_plugin::PluginCapabilitySummary;

pub(crate) use injection::build_plugin_injections;
pub(crate) use render::render_explicit_plugin_instructions;

pub(crate) use mentions::collect_explicit_plugin_mentions;
