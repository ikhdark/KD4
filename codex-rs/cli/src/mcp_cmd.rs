use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use codex_config::ConfigEdit;
use codex_config::ConfigEditsBuilder;
use codex_config::load_global_mcp_server_names;
use codex_config::types::McpServerConfig;
use codex_core::config::Config;
use codex_core::config::ConfigBuilder;
use codex_core::config::LoaderOverrides;
use codex_core_plugins::PluginsManager;
use codex_mcp::configured_mcp_servers;
use codex_utils_cli::CliConfigOverrides;
use codex_utils_cli::format_env_display;

pub(crate) const CONFIG_LOAD_FAILED: &str = "failed to load configuration";
const ENVIRONMENT_ENTRY_FORM: &str = "environment entries must be in KEY=VALUE form";

/// Subcommands:
/// - `list`   — list configured servers (with `--json`)
/// - `get`    — show a single server (with `--json`)
/// - `add`    — add a launcher to `config.toml` in the active Codex home (honors `CODEX_HOME`)
/// - `remove` — delete a server entry
#[derive(Debug, clap::Parser)]
pub struct McpCli {
    #[clap(flatten)]
    pub config_overrides: CliConfigOverrides,

    #[command(subcommand)]
    pub subcommand: McpSubcommand,
}

#[derive(Debug, clap::Subcommand)]
pub enum McpSubcommand {
    /// List the configured servers.
    List(ListArgs),
    /// Show one configured server.
    Get(GetArgs),
    /// Add a server to config.toml in the active Codex home.
    Add(AddArgs),
    /// Remove a server from config.toml in the active Codex home.
    Remove(RemoveArgs),
}

#[derive(Debug, clap::Parser)]
pub struct ListArgs {
    /// Output the configured servers as JSON.
    #[arg(long)]
    pub json: bool,

    /// Include static environment values in JSON output.
    #[arg(long, requires = "json")]
    pub show_secrets: bool,
}

#[derive(Debug, clap::Parser)]
pub struct GetArgs {
    /// Name of the MCP server to display.
    pub name: String,

    /// Output the server configuration as JSON.
    #[arg(long)]
    pub json: bool,

    /// Include static environment values in JSON output.
    #[arg(long, requires = "json")]
    pub show_secrets: bool,
}

#[derive(Debug, clap::Parser)]
#[command(override_usage = "codex mcp add [OPTIONS] <NAME> -- <COMMAND>...")]
pub struct AddArgs {
    /// Name for the MCP server configuration.
    pub name: String,

    /// Executable and arguments for the MCP server (no implicit shell).
    /// On Windows, use a native executable or explicitly invoke the interpreter for a script.
    #[arg(trailing_var_arg = true, required = true, num_args = 1..)]
    pub command: Vec<String>,

    /// Environment variables to set when launching the server.
    #[arg(long, value_parser = parse_env_pair, value_name = "KEY=VALUE")]
    pub env: Vec<(String, String)>,
}

#[derive(Debug, clap::Parser)]
pub struct RemoveArgs {
    /// Name of the MCP server configuration to remove.
    pub name: String,
}

impl McpCli {
    pub async fn run(self, loader_overrides: LoaderOverrides, cwd: Option<PathBuf>) -> Result<()> {
        let McpCli {
            config_overrides,
            subcommand,
        } = self;

        let config = load_command_config(&config_overrides, loader_overrides, cwd).await?;

        match subcommand {
            McpSubcommand::List(args) => {
                run_list(&config, args).await?;
            }
            McpSubcommand::Get(args) => {
                run_get(&config, args).await?;
            }
            McpSubcommand::Add(args) => {
                run_add(&config, args).await?;
            }
            McpSubcommand::Remove(args) => {
                run_remove(&config, args).await?;
            }
        }

        Ok(())
    }
}

async fn load_command_config(
    config_overrides: &CliConfigOverrides,
    loader_overrides: LoaderOverrides,
    cwd: Option<PathBuf>,
) -> Result<Config> {
    let overrides = config_overrides
        .parse_overrides()
        .map_err(anyhow::Error::msg)?;
    ConfigBuilder::default()
        .cli_overrides(overrides)
        .loader_overrides(loader_overrides)
        .fallback_cwd(cwd)
        .build()
        .await
        .context(CONFIG_LOAD_FAILED)
}

fn servers_not_written(codex_home: &std::path::Path) -> String {
    format!("failed to write MCP servers to {}", codex_home.display())
}

fn server_not_found(name: &str) -> String {
    format!("No MCP server named '{name}' found.")
}

async fn run_add(config: &Config, add_args: AddArgs) -> Result<()> {
    let AddArgs { name, command, env } = add_args;
    validate_server_name(&name)?;

    let codex_home = &config.codex_home;
    let mut command_parts = command.into_iter();
    let command = command_parts
        .next()
        .ok_or_else(|| anyhow!("command is required"))?;
    let env = if env.is_empty() {
        None
    } else {
        Some(env.into_iter().collect())
    };
    let new_entry = McpServerConfig {
        command,
        args: command_parts.collect(),
        env,
        env_vars: Vec::new(),
        cwd: None,
        enabled: true,
        required: false,
        supports_parallel_tool_calls: false,
        disabled_reason: None,
        startup_timeout_sec: None,
        tool_timeout_sec: None,
        default_tools_approval_mode: None,
        enabled_tools: None,
        disabled_tools: None,
        omit_tools_from: Vec::new(),
        tools: HashMap::new(),
    };

    ConfigEditsBuilder::new(codex_home)
        .with_edits([ConfigEdit::SetPath {
            segments: vec!["mcp_servers".to_string(), name.clone()],
            value: codex_config::serialize_mcp_server(&new_entry),
        }])
        .apply()
        .await
        .with_context(|| servers_not_written(codex_home))?;

    out_println!("Added global MCP server '{name}'.")?;

    Ok(())
}

async fn run_remove(config: &Config, remove_args: RemoveArgs) -> Result<()> {
    let RemoveArgs { name } = remove_args;

    validate_server_name(&name)?;

    let codex_home = &config.codex_home;
    let server_names = load_global_mcp_server_names(codex_home)
        .await
        .with_context(|| format!("failed to load MCP servers from {}", codex_home.display()))?;

    let removed = server_names.contains(&name);

    if removed {
        ConfigEditsBuilder::new(codex_home)
            .with_edits([ConfigEdit::ClearPath {
                segments: vec!["mcp_servers".to_string(), name.clone()],
            }])
            .apply()
            .await
            .with_context(|| servers_not_written(codex_home))?;
    }

    if removed {
        out_println!("Removed global MCP server '{name}'.")?;
    } else {
        out_println!("{}", server_not_found(&name))?;
    }

    Ok(())
}

async fn load_configured_servers(config: &Config) -> HashMap<String, McpServerConfig> {
    let plugins_manager = PluginsManager::new(config.codex_home.to_path_buf());
    configured_mcp_servers(&config.to_mcp_config(&plugins_manager).await)
}

fn inspection_json(name: &str, server: &McpServerConfig, show_secrets: bool) -> serde_json::Value {
    serde_json::json!({
        "name": name,
        "enabled": server.enabled,
        "required": server.required,
        "supports_parallel_tool_calls": server.supports_parallel_tool_calls,
        "default_tools_approval_mode": server.default_tools_approval_mode,
        "tools": server.tools,
        "disabled_reason": server.disabled_reason.as_ref().map(ToString::to_string),
        "command": server.command,
        "args": server.args,
        "env": inspection_values(server.env.as_ref(), show_secrets),
        "env_vars": server.env_vars,
        "cwd": server.cwd,
        "enabled_tools": server.enabled_tools,
        "disabled_tools": server.disabled_tools,
        "omit_tools_from": server.omit_tools_from,
        "startup_timeout_sec": server
            .startup_timeout_sec
            .map(|timeout| timeout.as_secs_f64()),
        "tool_timeout_sec": server
            .tool_timeout_sec
            .map(|timeout| timeout.as_secs_f64()),
    })
}

fn print_approval_modes(server: &McpServerConfig) -> Result<()> {
    if let Some(approval_mode) = server.default_tools_approval_mode {
        let approval_mode = approval_mode.as_str();
        out_println!("  default_tools_approval_mode: {approval_mode}")?;
    }
    let mut tools = server.tools.iter().collect::<Vec<_>>();
    tools.sort_by_key(|(name, _)| *name);
    for (name, tool) in tools {
        if let Some(mode) = tool.approval_mode {
            out_println!("  tools.{name:?}.approval_mode: {}", mode.as_str())?;
        }
    }
    Ok(())
}

async fn run_list(config: &Config, list_args: ListArgs) -> Result<()> {
    let mcp_servers = load_configured_servers(config).await;
    let mut entries: Vec<_> = mcp_servers.iter().collect();
    entries.sort_by_key(|(name, _)| *name);

    if list_args.json {
        let json_entries: Vec<_> = entries
            .into_iter()
            .map(|(name, cfg)| inspection_json(name, cfg, list_args.show_secrets))
            .collect();
        let output = serde_json::to_string_pretty(&json_entries)?;
        out_println!("{output}")?;
        return Ok(());
    }

    if entries.is_empty() {
        out_println!("No MCP servers configured yet. Try `codex mcp add my-tool -- my-command`.")?;
        return Ok(());
    }

    let rows: Vec<_> = entries
        .into_iter()
        .map(|(name, cfg)| {
            let args_display = if cfg.args.is_empty() {
                "-".to_string()
            } else {
                cfg.args.join(" ")
            };
            let env_display = format_env_display(cfg.env.as_ref(), &cfg.env_vars);
            let cwd_display = cfg
                .cwd
                .as_ref()
                .map(ToString::to_string)
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "-".to_string());
            [
                name.clone(),
                cfg.command.clone(),
                args_display,
                env_display,
                cwd_display,
                format_mcp_status(cfg),
            ]
        })
        .collect();

    let mut widths = [
        "Name".len(),
        "Command".len(),
        "Args".len(),
        "Env".len(),
        "Cwd".len(),
        "Status".len(),
    ];
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.len());
        }
    }

    out_println!(
        "{name:<name_w$}  {command:<cmd_w$}  {args:<args_w$}  {env:<env_w$}  {cwd:<cwd_w$}  {status:<status_w$}",
        name = "Name",
        command = "Command",
        args = "Args",
        env = "Env",
        cwd = "Cwd",
        status = "Status",
        name_w = widths[0],
        cmd_w = widths[1],
        args_w = widths[2],
        env_w = widths[3],
        cwd_w = widths[4],
        status_w = widths[5],
    )?;

    for row in &rows {
        out_println!(
            "{name:<name_w$}  {command:<cmd_w$}  {args:<args_w$}  {env:<env_w$}  {cwd:<cwd_w$}  {status:<status_w$}",
            name = row[0].as_str(),
            command = row[1].as_str(),
            args = row[2].as_str(),
            env = row[3].as_str(),
            cwd = row[4].as_str(),
            status = row[5].as_str(),
            name_w = widths[0],
            cmd_w = widths[1],
            args_w = widths[2],
            env_w = widths[3],
            cwd_w = widths[4],
            status_w = widths[5],
        )?;
    }

    Ok(())
}

async fn run_get(config: &Config, get_args: GetArgs) -> Result<()> {
    let mcp_servers = load_configured_servers(config).await;

    let Some(server) = mcp_servers.get(&get_args.name) else {
        bail!("{}", server_not_found(&get_args.name));
    };

    if get_args.json {
        let output = serde_json::to_string_pretty(&inspection_json(
            &get_args.name,
            server,
            get_args.show_secrets,
        ))?;
        out_println!("{output}")?;
        return Ok(());
    }

    if !server.enabled {
        if let Some(reason) = server.disabled_reason.as_ref() {
            out_println!("{name} (disabled: {reason})", name = get_args.name)?;
        } else {
            out_println!("{name} (disabled)", name = get_args.name)?;
        }
        return print_approval_modes(server);
    }

    out_println!("{}", get_args.name)?;
    out_println!("  enabled: {}", server.enabled)?;
    let format_tool_list = |tools: &Option<Vec<String>>| -> String {
        match tools {
            Some(list) if list.is_empty() => "[]".to_string(),
            Some(list) => list.join(", "),
            None => "-".to_string(),
        }
    };
    if server.enabled_tools.is_some() {
        let enabled_tools_display = format_tool_list(&server.enabled_tools);
        out_println!("  enabled_tools: {enabled_tools_display}")?;
    }
    if server.disabled_tools.is_some() {
        let disabled_tools_display = format_tool_list(&server.disabled_tools);
        out_println!("  disabled_tools: {disabled_tools_display}")?;
    }
    if !server.omit_tools_from.is_empty() {
        let surfaces = server.omit_tools_from.iter().map(|s| s.as_str()).collect::<Vec<_>>();
        out_println!("  omit_tools_from: {}", surfaces.join(", "))?;
    }
    out_println!("  command: {}", server.command)?;
    let args_display = if server.args.is_empty() {
        "-".to_string()
    } else {
        server.args.join(" ")
    };
    out_println!("  args: {args_display}")?;
    let cwd_display = server
        .cwd
        .as_ref()
        .map(ToString::to_string)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "-".to_string());
    out_println!("  cwd: {cwd_display}")?;
    let env_display = format_env_display(server.env.as_ref(), &server.env_vars);
    out_println!("  env: {env_display}")?;
    if let Some(timeout) = server.startup_timeout_sec {
        out_println!("  startup_timeout_sec: {}", timeout.as_secs_f64())?;
    }
    if let Some(timeout) = server.tool_timeout_sec {
        out_println!("  tool_timeout_sec: {}", timeout.as_secs_f64())?;
    }
    print_approval_modes(server)?;
    // The remove command can edit only the global config. An entry there
    // may be an overlay, so removing it need not remove the effective server.
    match load_global_mcp_server_names(&config.codex_home).await {
        Ok(names) if names.contains(&get_args.name) => {
            out_println!(
                "  remove global config entry: codex mcp remove {} (other sources are unchanged)",
                get_args.name
            )?;
        }
        Ok(_) => {
            out_println!("  remove: manage this server in its source configuration or plugin")?;
        }
        Err(_) => {
            out_println!("  remove: unable to determine whether the global config has an entry for this server")?;
        }
    }

    Ok(())
}

fn inspection_values(
    values: Option<&HashMap<String, String>>,
    show_secrets: bool,
) -> Option<HashMap<String, String>> {
    values.map(|values| {
        values
            .iter()
            .map(|(key, value)| {
                (
                    key.clone(),
                    if show_secrets {
                        value.clone()
                    } else {
                        "*****".to_string()
                    },
                )
            })
            .collect()
    })
}

fn parse_env_pair(raw: &str) -> Result<(String, String), String> {
    let mut parts = raw.splitn(2, '=');
    let key = parts
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ENVIRONMENT_ENTRY_FORM.to_string())?;
    let value = parts
        .next()
        .map(str::to_string)
        .ok_or_else(|| ENVIRONMENT_ENTRY_FORM.to_string())?;

    Ok((key.to_string(), value))
}

fn validate_server_name(name: &str) -> Result<()> {
    let is_valid = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');

    if is_valid {
        Ok(())
    } else {
        bail!("invalid server name '{name}' (use letters, numbers, '-', '_')");
    }
}

fn format_mcp_status(config: &McpServerConfig) -> String {
    if config.enabled {
        "enabled".to_string()
    } else if let Some(reason) = config.disabled_reason.as_ref() {
        format!("disabled: {reason}")
    } else {
        "disabled".to_string()
    }
}
