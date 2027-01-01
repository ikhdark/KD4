//! The marketplace subcommands and their output.

mod configured_sources;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use clap::Parser;
use codex_config::types::MarketplaceSourceType;
use codex_core::config::Config;
use codex_core::config::find_codex_home_async;
use codex_core_plugins::ConfiguredMarketplaceRootObservation;
use codex_core_plugins::PluginMarketplaceUpgradeOutcome;
use codex_core_plugins::PluginsConfigInput;
use codex_core_plugins::PluginsManager;
use codex_core_plugins::installed_marketplaces::marketplace_install_root;
use codex_core_plugins::marketplace::marketplace_root_dir;
use codex_core_plugins::marketplace_add::MarketplaceAddOutcome;
use codex_core_plugins::marketplace_add::MarketplaceAddRequest;
use codex_core_plugins::marketplace_add::add_marketplace;
use codex_core_plugins::marketplace_remove::MarketplaceRemoveOutcome;
use codex_core_plugins::marketplace_remove::MarketplaceRemoveRequest;
use codex_core_plugins::marketplace_remove::remove_marketplace;
use codex_login::CodexAuth;
use codex_protocol::auth::AuthMode;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_cli::CliConfigOverrides;
use serde::Serialize;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
pub(crate) use configured_sources::ConfiguredMarketplaceSnapshotIssue;
pub(crate) use configured_sources::JsonMarketplaceSource;
pub(crate) use configured_sources::configured_marketplace_snapshot_issues;
pub(crate) use configured_sources::configured_marketplace_sources;
use configured_sources::configured_marketplace_candidate_root;
use configured_sources::configured_marketplace_snapshot_issues_with;
use configured_sources::configured_marketplaces;
use configured_sources::configured_source_type;
use crate::mcp_cmd::CONFIG_LOAD_FAILED;

pub(crate) const CODEX_HOME_UNRESOLVED: &str = "failed to resolve CODEX_HOME";

#[derive(Debug, Parser)]
#[command(bin_name = "codex plugin marketplace")]
pub struct MarketplaceCli {
    #[clap(skip)]
    pub config_overrides: CliConfigOverrides,

    #[command(subcommand)]
    subcommand: MarketplaceSubcommand,
}

#[derive(Debug, clap::Subcommand)]
enum MarketplaceSubcommand {
    /// Add a local or Git marketplace to the configured marketplace sources.
    Add(AddMarketplaceArgs),

    /// List plugin marketplaces Codex is currently considering and their roots.
    List(ListMarketplaceArgs),

    /// Refresh configured Git marketplace snapshots.
    ///
    /// Omit MARKETPLACE_NAME to upgrade all configured Git marketplaces.
    Upgrade(UpgradeMarketplaceArgs),

    /// Remove a configured marketplace source by name.
    Remove(RemoveMarketplaceArgs),
}

#[derive(Debug, Parser)]
#[command(
    bin_name = "codex plugin marketplace add",
    after_help = "Examples:\n  codex plugin marketplace add ./path/to/marketplace\n  codex plugin marketplace add owner/repo --ref main\n  codex plugin marketplace add https://github.com/owner/repo --sparse plugins/foo"
)]
struct AddMarketplaceArgs {
    /// Marketplace source: a local path, owner/repo[@ref], HTTPS Git URL, or SSH Git URL.
    #[arg(value_name = "SOURCE")]
    source: String,

    /// Git ref to fetch for Git marketplace sources.
    #[arg(long = "ref", value_name = "REF")]
    ref_name: Option<String>,

    /// Sparse checkout path for Git marketplace sources. Can be repeated.
    #[arg(
        long = "sparse",
        value_name = "PATH",
        action = clap::ArgAction::Append
    )]
    sparse_paths: Vec<String>,

    /// Output add result as JSON.
    #[arg(long = "json")]
    json: bool,
}

#[derive(Debug, Parser)]
#[command(bin_name = "codex plugin marketplace list")]
struct ListMarketplaceArgs {
    /// Output marketplace list as JSON.
    #[arg(long = "json")]
    json: bool,
}

#[derive(Debug, Parser)]
#[command(
    bin_name = "codex plugin marketplace upgrade",
    after_help = "Examples:\n  codex plugin marketplace upgrade\n  codex plugin marketplace upgrade debug"
)]
struct UpgradeMarketplaceArgs {
    /// Optional configured marketplace name to upgrade. Omit to upgrade all Git marketplaces.
    #[arg(value_name = "MARKETPLACE_NAME")]
    marketplace_name: Option<String>,

    /// Output upgrade result as JSON.
    #[arg(long = "json")]
    json: bool,
}

#[derive(Debug, Parser)]
#[command(
    bin_name = "codex plugin marketplace remove",
    after_help = "Example:\n  codex plugin marketplace remove debug"
)]
struct RemoveMarketplaceArgs {
    /// Configured marketplace name to remove.
    #[arg(value_name = "MARKETPLACE_NAME")]
    marketplace_name: String,

    /// Output remove result as JSON.
    #[arg(long = "json")]
    json: bool,
}

impl MarketplaceCli {
    pub async fn run(self) -> Result<()> {
        let MarketplaceCli {
            config_overrides,
            subcommand,
        } = self;

        let overrides = config_overrides
            .parse_overrides()
            .map_err(anyhow::Error::msg)?;

        match subcommand {
            MarketplaceSubcommand::Add(args) => run_add(overrides, args).await?,
            MarketplaceSubcommand::List(args) => run_list(overrides, args).await?,
            MarketplaceSubcommand::Upgrade(args) => run_upgrade(overrides, args).await?,
            MarketplaceSubcommand::Remove(args) => run_remove(overrides, args).await?,
        }

        Ok(())
    }
}

async fn run_add(overrides: Vec<(String, toml::Value)>, args: AddMarketplaceArgs) -> Result<()> {
    let AddMarketplaceArgs {
        source,
        ref_name,
        sparse_paths,
        json,
    } = args;

    let config = Config::load_with_cli_overrides(overrides)
        .await
        .context(CONFIG_LOAD_FAILED)?;
    let outcome = add_marketplace(
        config.codex_home.to_path_buf(),
        config.config_layer_stack.requirements().clone(),
        MarketplaceAddRequest {
            source,
            ref_name,
            sparse_paths,
        },
    )
    .await?;

    if json {
        let output = JsonMarketplaceAddOutput::from_outcome(outcome);
        out_println!("{}", serde_json::to_string_pretty(&output)?)?;
        return Ok(());
    }

    if outcome.already_added {
        out_println!(
            "Marketplace `{}` is already added from {}.",
            outcome.marketplace_name, outcome.source_display
        )?;
    } else {
        out_println!(
            "{} marketplace `{}` from {}.",
            if outcome.replaced { "Replaced" } else { "Added" },
            outcome.marketplace_name,
            outcome.source_display
        )?;
    }
    out_println!(
        "Installed marketplace root: {}",
        outcome.installed_root.as_path().display()
    )?;

    Ok(())
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonMarketplaceAddOutput {
    marketplace_name: String,
    installed_root: String,
    already_added: bool,
}

impl JsonMarketplaceAddOutput {
    fn from_outcome(outcome: MarketplaceAddOutcome) -> Self {
        Self {
            marketplace_name: outcome.marketplace_name,
            installed_root: outcome.installed_root.as_path().display().to_string(),
            already_added: outcome.already_added,
        }
    }
}

async fn run_list(overrides: Vec<(String, toml::Value)>, args: ListMarketplaceArgs) -> Result<()> {
    let config = Config::load_with_cli_overrides(overrides)
        .await
        .context(CONFIG_LOAD_FAILED)?;
    let manager = PluginsManager::new(config.codex_home.to_path_buf());
    manager.set_auth_mode(load_cli_auth_mode(&config).await?);
    let plugins_input = config.plugins_config_input();
    let codex_home = config.codex_home.to_path_buf();
    let ListMarketplaceArgs { json } = args;
    let (marketplaces, load_issues, marketplace_sources) = tokio::task::spawn_blocking(move || {
        let (listing, observations) = manager
            .discover_marketplaces_for_config_with_observations(&plugins_input)
            .context("failed to list plugin marketplaces")?;
        let mut load_issues = configured_marketplace_snapshot_issues_with(
            &codex_home,
            &plugins_input,
            &listing.errors,
            /*marketplace_name*/ None,
            |_, _, root, is_git| {
                let Ok(root) = AbsolutePathBuf::try_from(root) else {
                    // A relative local root cannot yield an absolute manifest.
                    return (!is_git).then_some(None);
                };
                let observation = observations.get(&root)?;
                (!is_git || observation.git_source_matches)
                    .then(|| observation.manifest_path.clone())
            },
        );
        for error in listing.errors {
            if !load_issues.iter().any(|issue| {
                issue.path.as_path() == error.path.as_path() && issue.message == error.message
            }) {
                load_issues.push(ConfiguredMarketplaceSnapshotIssue {
                    marketplace_name: error.path.display().to_string(),
                    path: error.path.to_path_buf(),
                    message: error.message,
                });
            }
        }
        let marketplace_sources = if json && load_issues.is_empty() {
            configured_marketplace_sources_by_root(&codex_home, &plugins_input, &observations)
        } else {
            HashMap::new()
        };
        Ok::<_, anyhow::Error>((listing.marketplaces, load_issues, marketplace_sources))
    })
    .await
    .context("plugin marketplace discovery worker failed")??;
    if !load_issues.is_empty() {
        let issue_lines = load_issues
            .iter()
            .map(std::string::ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        bail!("failed to load marketplace(s):\n{issue_lines}");
    }
    if json {
        let output =
            JsonMarketplaceListOutput::from_marketplaces(marketplaces, &marketplace_sources);
        out_println!("{}", serde_json::to_string_pretty(&output)?)?;
        return Ok(());
    }

    if marketplaces.is_empty() {
        out_println!("No plugin marketplaces in scope.")?;
        return Ok(());
    }

    let mut seen_roots = HashSet::new();
    let mut rows = Vec::new();
    for marketplace in marketplaces {
        let Ok(root) = marketplace_root_dir(&marketplace.path) else {
            continue;
        };
        if !seen_roots.insert(root.clone()) {
            continue;
        }
        rows.push((marketplace.name, root));
    }

    let marketplace_width = rows
        .iter()
        .map(|(name, _)| name.len())
        .max()
        .unwrap_or("MARKETPLACE".len())
        .max("MARKETPLACE".len());

    out_println!("{:<marketplace_width$}  ROOT", "MARKETPLACE")?;
    for (marketplace_name, root) in rows {
        out_println!(
            "{:<marketplace_width$}  {}",
            marketplace_name,
            root.display()
        )?;
    }

    Ok(())
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonMarketplaceListOutput {
    marketplaces: Vec<JsonMarketplaceListEntry>,
}

impl JsonMarketplaceListOutput {
    fn from_marketplaces(
        marketplaces: Vec<codex_core_plugins::marketplace::Marketplace>,
        marketplace_sources: &HashMap<PathBuf, JsonMarketplaceSource>,
    ) -> Self {
        let mut seen_roots = HashSet::new();
        let marketplaces = marketplaces
            .into_iter()
            .filter_map(|marketplace| {
                let root = marketplace_root_dir(&marketplace.path).ok()?;
                if !seen_roots.insert(root.clone()) {
                    return None;
                }
                Some(JsonMarketplaceListEntry {
                    marketplace_source: marketplace_sources.get(root.as_path()).cloned(),
                    name: marketplace.name,
                    root: root.display().to_string(),
                })
            })
            .collect();

        Self { marketplaces }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonMarketplaceListEntry {
    name: String,
    root: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    marketplace_source: Option<JsonMarketplaceSource>,
}

fn configured_marketplace_sources_by_root(
    codex_home: &Path,
    plugins_input: &PluginsConfigInput,
    observations: &HashMap<AbsolutePathBuf, ConfiguredMarketplaceRootObservation>,
) -> HashMap<PathBuf, JsonMarketplaceSource> {
    let default_install_root = marketplace_install_root(codex_home);
    configured_marketplaces(plugins_input, codex_home)
        .iter()
        .filter_map(|(marketplace_name, marketplace)| {
            let source = JsonMarketplaceSource::from_config(marketplace)?;
            let source_type = configured_source_type(marketplace)?;
            let root = configured_marketplace_candidate_root(
                marketplace_name,
                source_type,
                Some(&source.source),
                &default_install_root,
            )?;
            let candidate_root = AbsolutePathBuf::try_from(root.as_path()).ok()?;
            let observation = observations.get(&candidate_root)?;
            (source_type != MarketplaceSourceType::Git || observation.git_source_matches)
                .then_some((root, source))
        })
        .collect()
}

fn marketplace_config_reload(
    overrides: Vec<(String, toml::Value)>,
) -> codex_core_plugins::marketplace_upgrade::ConfigLayerReload {
    let runtime = tokio::runtime::Handle::current();
    std::sync::Arc::new(move || runtime.block_on(async {
        Config::load_with_cli_overrides(overrides.clone()).await
            .map(|config| config.config_layer_stack.as_ref().clone())
    }))
}

async fn run_upgrade(
    overrides: Vec<(String, toml::Value)>,
    args: UpgradeMarketplaceArgs,
) -> Result<()> {
    let UpgradeMarketplaceArgs {
        marketplace_name,
        json,
    } = args;
    let config = Config::load_with_cli_overrides(overrides.clone())
        .await
        .context(CONFIG_LOAD_FAILED)?;
    let codex_home = find_codex_home_async()
        .await
        .context(CODEX_HOME_UNRESOLVED)?;
    let manager = PluginsManager::new(codex_home.to_path_buf());
    let plugins_input = config.plugins_config_input();
    let reload_config = marketplace_config_reload(overrides);
    let selected_name = marketplace_name.clone();
    let outcome = tokio::task::spawn_blocking(move || manager
        .upgrade_configured_marketplaces_for_config(
            &plugins_input, selected_name.as_deref(), &reload_config,
        ))
        .await?
        .map_err(anyhow::Error::msg)?;
    if json {
        print_upgrade_outcome_json(&outcome)
    } else {
        print_upgrade_outcome(&outcome, marketplace_name.as_deref())
    }
}

async fn run_remove(
    overrides: Vec<(String, toml::Value)>,
    args: RemoveMarketplaceArgs,
) -> Result<()> {
    let RemoveMarketplaceArgs {
        marketplace_name,
        json,
    } = args;
    let codex_home = find_codex_home_async()
        .await
        .context(CODEX_HOME_UNRESOLVED)?;
    let outcome = remove_marketplace(
        codex_home.to_path_buf(),
        marketplace_config_reload(overrides),
        MarketplaceRemoveRequest { marketplace_name },
    )
    .await?;
    for (plugin, reason) in &outcome.kept_plugins {
        eprintln!("Plugin `{plugin}` is still installed: {reason}");
    }

    if json {
        let output = JsonMarketplaceRemoveOutput::from_outcome(outcome);
        out_println!("{}", serde_json::to_string_pretty(&output)?)?;
        return Ok(());
    }

    out_println!("Removed marketplace `{}`.", outcome.marketplace_name)?;
    if let Some(installed_root) = outcome.removed_installed_root {
        out_println!(
            "Removed installed marketplace root: {}",
            installed_root.as_path().display()
        )?;
    }
    for plugin in outcome.uninstalled_plugins {
        out_println!("Uninstalled plugin `{plugin}`.")?;
    }

    Ok(())
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonMarketplaceRemoveOutput {
    marketplace_name: String,
    installed_root: Option<String>,
    uninstalled_plugins: Vec<String>,
}

impl JsonMarketplaceRemoveOutput {
    fn from_outcome(outcome: MarketplaceRemoveOutcome) -> Self {
        Self {
            marketplace_name: outcome.marketplace_name,
            installed_root: outcome
                .removed_installed_root
                .map(|root| root.as_path().display().to_string()),
            uninstalled_plugins: outcome.uninstalled_plugins,
        }
    }
}

fn upgrade_failed(marketplace_name: &str, message: &str) -> String {
    format!("Failed to upgrade marketplace `{marketplace_name}`: {message}")
}

fn print_upgrade_outcome_json(outcome: &PluginMarketplaceUpgradeOutcome) -> Result<()> {
    for error in &outcome.errors {
        eprintln!("{}", upgrade_failed(&error.marketplace_name, &error.message));
    }

    let output = JsonMarketplaceUpgradeOutput::from_outcome(outcome);
    out_println!("{}", serde_json::to_string_pretty(&output)?)?;
    if !outcome.all_succeeded() {
        bail!("{} upgrade failure(s) occurred.", outcome.errors.len());
    }
    Ok(())
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonMarketplaceUpgradeOutput {
    selected_marketplaces: Vec<String>,
    upgraded_roots: Vec<String>,
    errors: Vec<JsonMarketplaceUpgradeError>,
}

impl JsonMarketplaceUpgradeOutput {
    fn from_outcome(outcome: &PluginMarketplaceUpgradeOutcome) -> Self {
        Self {
            selected_marketplaces: outcome.selected_marketplaces.clone(),
            upgraded_roots: outcome
                .upgraded_roots
                .iter()
                .map(|root| root.display().to_string())
                .collect(),
            errors: outcome
                .errors
                .iter()
                .map(|error| JsonMarketplaceUpgradeError {
                    marketplace_name: error.marketplace_name.clone(),
                    message: error.message.clone(),
                })
                .collect(),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonMarketplaceUpgradeError {
    marketplace_name: String,
    message: String,
}

fn print_upgrade_outcome(
    outcome: &PluginMarketplaceUpgradeOutcome,
    marketplace_name: Option<&str>,
) -> Result<()> {
    for error in &outcome.errors {
        eprintln!("{}", upgrade_failed(&error.marketplace_name, &error.message));
    }

    let selection_label = marketplace_name.unwrap_or("all configured Git marketplaces");
    if outcome.selected_marketplaces.is_empty() {
        out_println!("No configured Git marketplaces to upgrade.")?;
    } else if outcome.upgraded_roots.is_empty() {
        if !outcome.all_succeeded() {
            out_println!("No marketplace upgrades completed.")?;
        } else if marketplace_name.is_some() {
            out_println!("Marketplace `{selection_label}` is already up to date.")?;
        } else {
            out_println!("All configured Git marketplaces are already up to date.")?;
        }
    } else if marketplace_name.is_some() {
        out_println!("Upgraded marketplace `{selection_label}` to the latest configured revision.")?;
        for root in &outcome.upgraded_roots {
            out_println!("Installed marketplace root: {}", root.display())?;
        }
    } else {
        out_println!("Upgraded {} marketplace(s).", outcome.upgraded_roots.len())?;
        for root in &outcome.upgraded_roots {
            out_println!("Installed marketplace root: {}", root.display())?;
        }
    }

    if !outcome.all_succeeded() {
        bail!("{} upgrade failure(s) occurred.", outcome.errors.len());
    }
    Ok(())
}

pub(crate) async fn load_cli_auth_mode(config: &Config) -> std::io::Result<Option<AuthMode>> {
    match CodexAuth::from_auth_storage(&config.codex_home).await {
        Ok(auth) => Ok(auth.map(|auth| auth.auth_mode())),
        Err(err) if codex_login::AuthFileSizeError::from_io(&err).is_some() => Err(err),
        Err(_) => Ok(None),
    }
}
