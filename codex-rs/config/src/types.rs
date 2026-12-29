//! Types used to define loaded and effective Codex configuration values.

// Note this file should generally be restricted to simple struct/enum
// definitions that do not contain business logic.

mod analytics;
mod apps;
mod marketplaces;
mod otel;
mod plugins;
mod shell_environment;
mod windows;
mod workspace_plugins;

pub use crate::mcp_types::AppToolApproval;
pub use crate::mcp_types::McpServerConfig;
pub use crate::mcp_types::McpServerDisabledReason;
pub use crate::mcp_types::McpServerEnvVar;
pub use crate::mcp_types::McpServerToolConfig;
pub use crate::mcp_types::McpToolSurface;
pub use crate::mcp_types::RawMcpServerConfig;
pub use codex_protocol::config_types::OtelHttpProtocol;
pub use codex_protocol::config_types::OtelTlsConfig;
pub use codex_protocol::config_types::Personality;
pub use codex_protocol::config_types::ServiceTier;
pub use analytics::AnalyticsConfigToml;
pub use apps::AppConfig;
pub use apps::AppToolConfig;
pub use apps::AppToolsConfig;
pub use apps::AppsConfigToml;
pub use apps::AppsDefaultConfig;
pub use marketplaces::MarketplaceConfig;
pub use marketplaces::MarketplaceSourceType;
pub use otel::DEFAULT_OTEL_ENVIRONMENT;
pub use otel::OtelConfig;
pub use otel::OtelConfigToml;
pub use otel::OtelExporterKind;
pub use plugins::PluginConfig;
pub use plugins::PluginMcpServerConfig;
pub use shell_environment::ShellEnvironmentPolicyToml;
pub use windows::WindowsToml;
pub use workspace_plugins::WorkspacePluginPolicy;

const fn default_enabled() -> bool {
    true
}
