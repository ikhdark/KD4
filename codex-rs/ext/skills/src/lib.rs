//! Combine host and executor catalogs for prompt and turn-input contributions.
//! Provider selection belongs to the host; mention resolution uses the settled catalog.

pub mod catalog;
mod config;
mod extension;
mod fragments;
pub mod provider;
mod render;
mod selection;
mod sources;
mod state;
mod world_state;

pub use config::SkillsExtensionConfig;
pub use extension::install;
pub use extension::install_with_providers;
pub use provider::ExecutorSkillProvider;
pub use provider::HostSkillProvider;
pub use provider::SkillProvider;
pub use sources::SkillProviderSource;
pub use sources::SkillProviders;
