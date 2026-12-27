//! Types used to define loaded and effective Codex configuration values.

// Note this file should generally be restricted to simple struct/enum
// definitions that do not contain business logic.

mod analytics;
mod apps;
mod feedback;
mod file_opener;
mod history;
mod marketplaces;
mod notice;
mod otel;
mod plugins;
mod shell_environment;
mod tool_suggest;
mod tui;
mod windows;
mod workspace_plugins;

pub use crate::mcp_types::AppToolApproval;
pub use crate::mcp_types::McpServerConfig;
pub use crate::mcp_types::McpServerDisabledReason;
pub use crate::mcp_types::McpServerEnvVar;
pub use crate::mcp_types::McpServerToolConfig;
pub use crate::mcp_types::McpToolSurface;
pub use crate::mcp_types::RawMcpServerConfig;
pub use codex_protocol::config_types::AltScreenMode;
pub use codex_protocol::config_types::OtelHttpProtocol;
pub use codex_protocol::config_types::OtelTlsConfig;
pub use codex_protocol::config_types::Personality;
pub use codex_protocol::config_types::ServiceTier;

pub use crate::tui_keymap::KeybindingSpec;
pub use crate::tui_keymap::KeybindingsSpec;
pub use crate::tui_keymap::MAX_FUNCTION_KEY;
pub use crate::tui_keymap::TuiApprovalKeymap;
pub use crate::tui_keymap::TuiChatKeymap;
pub use crate::tui_keymap::TuiComposerKeymap;
pub use crate::tui_keymap::TuiEditorKeymap;
pub use crate::tui_keymap::TuiGlobalKeymap;
pub use crate::tui_keymap::TuiKeymap;
pub use crate::tui_keymap::TuiListKeymap;
pub use crate::tui_keymap::TuiPagerKeymap;
pub use crate::tui_keymap::TuiVimNormalKeymap;
pub use crate::tui_keymap::TuiVimOperatorKeymap;
pub use analytics::AnalyticsConfigToml;
pub use apps::AppConfig;
pub use apps::AppToolConfig;
pub use apps::AppToolsConfig;
pub use apps::AppsConfigToml;
pub use apps::AppsDefaultConfig;
pub use feedback::FeedbackConfigToml;
pub use file_opener::UriBasedFileOpener;
pub use history::History;
pub use history::HistoryPersistence;
pub use marketplaces::MarketplaceConfig;
pub use marketplaces::MarketplaceSourceType;
pub use notice::Notice;
pub use otel::DEFAULT_OTEL_ENVIRONMENT;
pub use otel::OtelConfig;
pub use otel::OtelConfigToml;
pub use otel::OtelExporterKind;
pub use plugins::PluginConfig;
pub use plugins::PluginMcpServerConfig;
pub use shell_environment::ShellEnvironmentPolicyToml;
pub use tool_suggest::ToolSuggestConfig;
pub use tool_suggest::ToolSuggestDisabledTool;
pub use tool_suggest::ToolSuggestDiscoverable;
pub use tool_suggest::ToolSuggestDiscoverableType;
pub use tui::ModelAvailabilityNuxConfig;
pub use tui::NotificationCondition;
pub use tui::NotificationMethod;
pub use tui::Notifications;
pub use tui::SessionPickerViewMode;
pub use tui::Tui;
pub use tui::TuiNotificationSettings;
pub use tui::TuiPetAnchor;
pub use windows::WindowsSandboxModeToml;
pub use windows::WindowsToml;
pub use workspace_plugins::WorkspacePluginPolicy;

const fn default_enabled() -> bool {
    true
}
