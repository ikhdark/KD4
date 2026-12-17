mod activation;
pub(crate) mod git;

use self::activation::InstalledMarketplaceMetadata;
use self::activation::activate_marketplace_root;
pub(crate) use self::activation::check_git_marketplace_metadata_size;
use self::activation::installed_marketplace_metadata_matches;
pub(crate) use self::activation::installed_marketplace_source_identity;
use self::activation::read_installed_marketplace_metadata;
pub(crate) use self::activation::recorded_git_marketplace_source_matches;
pub(crate) use self::activation::write_installed_marketplace_metadata;
use self::git::acquire_git_revision;
use self::git::resolve_git_revision;
use crate::installed_marketplaces::marketplace_install_root;
use crate::installed_marketplaces::try_lock_marketplace_operation;
use crate::marketplace::validate_marketplace_root;
use crate::marketplace_add::MarketplaceSource;
use crate::marketplace_add::canonicalize_configured_git_source;
use crate::marketplace_add::canonicalize_git_sparse_paths;
use crate::marketplace_policy::MarketplacePolicy;
use codex_config::CONFIG_TOML_FILE;
use codex_config::ConfigLayerSource;
use codex_config::ConfigLayerStack;
use codex_config::MarketplaceConfigUpdate;
use codex_config::record_user_marketplace;
use codex_config::types::MarketplaceConfig;
use codex_config::types::MarketplaceSourceType;
use codex_plugin::validate_plugin_segment;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;

/// Reload the initiating operation's layers and overrides, from a blocking worker.
pub type ConfigLayerReload = Arc<dyn Fn() -> std::io::Result<ConfigLayerStack> + Send + Sync>;

const MARKETPLACE_UPGRADE_GIT_TIMEOUT: Duration = Duration::from_secs(30);
const MARKETPLACE_UPGRADE_PREPARE_CONCURRENCY: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredMarketplaceUpgradeError {
    pub marketplace_name: String,
    pub message: String,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ConfiguredMarketplaceUpgradeOutcome {
    pub selected_marketplaces: Vec<String>,
    pub upgraded_roots: Vec<AbsolutePathBuf>,
    pub errors: Vec<ConfiguredMarketplaceUpgradeError>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ConfiguredGitMarketplace {
    name: String,
    source: MarketplaceSource,
    sparse_paths: Vec<String>,
    last_revision: Option<String>,
}

struct PreparedMarketplaceUpgrade {
    observed_metadata: Option<InstalledMarketplaceMetadata>,
    remote_revision: String,
    staged: Option<(TempDir, String)>,
}

#[derive(Default)]
struct ConfiguredGitMarketplaceLoadOutcome {
    marketplaces: Vec<ConfiguredGitMarketplace>,
    errors: Vec<ConfiguredMarketplaceUpgradeError>,
}

impl ConfiguredMarketplaceUpgradeOutcome {
    pub fn all_succeeded(&self) -> bool {
        self.errors.is_empty()
    }
}

pub fn upgrade_configured_git_marketplaces(
    codex_home: &Path,
    config_layer_stack: &ConfigLayerStack,
    marketplace_name: Option<&str>,
    reload_config: &ConfigLayerReload,
) -> ConfiguredMarketplaceUpgradeOutcome {
    let loaded = load_configured_git_marketplaces(config_layer_stack);
    let marketplaces = loaded
        .marketplaces
        .into_iter()
        .filter(|marketplace| marketplace_name.is_none_or(|name| marketplace.name.as_str() == name))
        .collect::<Vec<_>>();
    let mut errors = loaded
        .errors
        .into_iter()
        .filter(|error| marketplace_name.is_none_or(|name| error.marketplace_name.as_str() == name))
        .collect::<Vec<_>>();
    if marketplaces.is_empty() && errors.is_empty() {
        return ConfiguredMarketplaceUpgradeOutcome::default();
    }

    let install_root = marketplace_install_root(codex_home);
    let mut selected_marketplaces = marketplaces
        .iter()
        .map(|marketplace| marketplace.name.clone())
        .chain(errors.iter().map(|error| error.marketplace_name.clone()))
        .collect::<Vec<_>>();
    selected_marketplaces.sort_unstable();
    selected_marketplaces.dedup();
    let mut upgraded_roots = Vec::new();
    let policy = MarketplacePolicy::from_requirements(config_layer_stack.requirements());
    let base_config = AbsolutePathBuf::resolve_path_against_base(CONFIG_TOML_FILE, codex_home);
    let jobs = marketplaces
        .into_iter()
        .map(|marketplace| {
            let record_in_base_config =
                marketplace_is_base_config_entry(config_layer_stack, &base_config, &marketplace.name);
            (marketplace, record_in_base_config)
        })
        .collect::<Vec<_>>();
    let prepare = |(marketplace, record_in_base_config): &(ConfiguredGitMarketplace, bool)| {
        policy.validate_source(&marketplace.source)?;
        prepare_marketplace_upgrade(
            codex_home,
            &install_root,
            marketplace,
            reload_config,
            &base_config,
            *record_in_base_config,
        )
    };
    // A finished private checkout still occupies a slot until publication.
    // Preserve configured ordering in the returned roots and errors.
    let mut results = std::thread::scope(|scope| {
        let (send, receive) = std::sync::mpsc::channel();
        let launch = |index: usize| {
            let runner = &prepare;
            let job = &jobs[index];
            let done = send.clone();
            let run = move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| runner(job)))
                    .unwrap_or_else(|_| Err("marketplace upgrade worker panicked".to_string()));
                let _ = done.send((index, result));
            };
            if jobs.len() == 1 || std::thread::Builder::new().spawn_scoped(scope, run).is_err() {
                let _ = send.send((index, prepare(job)));
            }
        };
        let mut next = 0;
        while next < jobs.len().min(MARKETPLACE_UPGRADE_PREPARE_CONCURRENCY) {
            launch(next);
            next += 1;
        }
        let mut results = Vec::with_capacity(jobs.len());
        for _ in 0..jobs.len() {
            let (index, prepared) = receive.recv().unwrap_or_else(|error| panic!("one completion per marketplace job: {error:?}"));
            let (marketplace, record_in_base_config) = &jobs[index];
            let result = prepared.and_then(|prepared| {
                publish_marketplace_upgrade(
                    codex_home,
                    &install_root,
                    marketplace,
                    reload_config,
                    &base_config,
                    *record_in_base_config,
                    prepared,
                )
            });
            results.push((index, result));
            if next < jobs.len() {
                launch(next);
                next += 1;
            }
        }
        results
    });
    results.sort_unstable_by_key(|(index, _)| *index);
    for (index, result) in results {
        match result {
            Ok(Some(upgraded_root)) => upgraded_roots.push(upgraded_root),
            Ok(None) => {}
            Err(message) => errors.push(ConfiguredMarketplaceUpgradeError {
                marketplace_name: jobs[index].0.name.clone(),
                message,
            }),
        }
    }

    ConfiguredMarketplaceUpgradeOutcome {
        selected_marketplaces,
        upgraded_roots,
        errors,
    }
}

fn marketplace_is_base_config_entry(
    stack: &ConfigLayerStack,
    base_config: &AbsolutePathBuf,
    marketplace_name: &str,
) -> bool {
    stack
        .layers_high_to_low()
        .into_iter()
        .find(|layer| {
            layer.config.get("marketplaces")
                .and_then(|marketplaces| marketplaces.get(marketplace_name))
                .is_some()
        })
        .is_some_and(|layer| {
            matches!(
                &layer.name,
                ConfigLayerSource::User { file, profile: None } if file == base_config
            )
        })
}

fn load_configured_git_marketplaces(
    config_layer_stack: &ConfigLayerStack,
) -> ConfiguredGitMarketplaceLoadOutcome {
    let user_config = config_layer_stack.effective_config();
    let Some(marketplaces) = user_config
        .get("marketplaces")
        .and_then(toml::Value::as_table)
    else {
        return ConfiguredGitMarketplaceLoadOutcome::default();
    };

    let mut outcome = ConfiguredGitMarketplaceLoadOutcome::default();
    for (name, marketplace) in marketplaces {
        match parse_configured_git_marketplace(name, marketplace) {
            Ok(Some(marketplace)) => outcome.marketplaces.push(marketplace),
            Ok(None) => {}
            Err(message) => outcome.errors.push(ConfiguredMarketplaceUpgradeError {
                marketplace_name: name.clone(),
                message,
            }),
        }
    }
    outcome
        .marketplaces
        .sort_unstable_by(|left, right| left.name.cmp(&right.name));
    outcome
        .errors
        .sort_unstable_by(|left, right| left.marketplace_name.cmp(&right.marketplace_name));
    outcome
}

pub(crate) fn configured_git_marketplace_source_identity(
    name: &str,
    marketplace: &toml::Value,
) -> Result<String, String> {
    let marketplace = parse_configured_git_marketplace(name, marketplace)?
        .ok_or_else(|| "marketplace is not configured as a Git source".to_string())?;
    let (source, ref_name) = marketplace.git_source();
    git_marketplace_source_identity(source, ref_name, &marketplace.sparse_paths)
}

pub(crate) fn git_marketplace_source_identity(
    source: &str,
    ref_name: Option<&str>,
    sparse_paths: &[String],
) -> Result<String, String> {
    activation::git_source_identity(source, ref_name, sparse_paths)
}

fn parse_configured_git_marketplace(
    name: &str,
    marketplace: &toml::Value,
) -> Result<Option<ConfiguredGitMarketplace>, String> {
    if marketplace.get("source_type").and_then(toml::Value::as_str) != Some("git") {
        return Ok(None);
    }
    let marketplace = marketplace
        .clone()
        .try_into::<MarketplaceConfig>()
        .map_err(|err| format!("invalid configured Git marketplace: {err}"))?;
    let MarketplaceConfig {
        last_updated: _,
        last_revision,
        source_type,
        source,
        ref_name,
        sparse_paths,
    } = marketplace;
    if source_type != Some(MarketplaceSourceType::Git) {
        return Ok(None);
    }
    let raw_source =
        source.ok_or_else(|| "configured Git marketplace is missing source".to_string())?;
    let source = canonicalize_configured_git_source(&raw_source, ref_name)
        .map_err(|err| format!("invalid configured Git marketplace source: {err}"))?;
    let mut sparse_paths = sparse_paths.unwrap_or_default();
    canonicalize_git_sparse_paths(&mut sparse_paths);
    Ok(Some(ConfiguredGitMarketplace {
        name: name.to_string(),
        source,
        sparse_paths,
        last_revision,
    }))
}

fn prepare_marketplace_upgrade(
    codex_home: &Path,
    install_root: &Path,
    marketplace: &ConfiguredGitMarketplace,
    reload_config: &ConfigLayerReload,
    base_config: &AbsolutePathBuf,
    record_in_base_config: bool,
) -> Result<PreparedMarketplaceUpgrade, String> {
    validate_plugin_segment(&marketplace.name, "marketplace name")?;
    let (source, ref_name) = marketplace.git_source();
    let destination = install_root.join(&marketplace.name);
    let (observed_metadata, existing_root_valid) = {
        let _operation = try_lock_marketplace_operation(codex_home, &marketplace.name)
            .map_err(|err| format!("marketplace operation is busy or unavailable: {err}"))?;
        ensure_configured_git_marketplace_unchanged(
            reload_config,
            marketplace,
            base_config,
            record_in_base_config,
        )?;
        ensure_installed_marketplace_source(&destination, marketplace)?;
        (
            read_installed_marketplace_metadata(&destination)?,
            valid_marketplace_name(&destination, marketplace),
        )
    };

    // Network lookup and checkout run against private staging, not the live lease.
    check_git_marketplace_metadata_size(source, ref_name, &marketplace.sparse_paths)?;
    let (remote_revision, selected_ref) = resolve_git_revision(source, ref_name, MARKETPLACE_UPGRADE_GIT_TIMEOUT)?;
    if existing_root_valid
        && observed_metadata.as_ref().is_some_and(|metadata| metadata.revision == remote_revision)
    {
        return Ok(PreparedMarketplaceUpgrade {
            observed_metadata,
            remote_revision,
            staged: None,
        });
    }

    let staging_parent = install_root.join(".staging");
    std::fs::create_dir_all(&staging_parent).map_err(|err| {
        format!(
            "failed to create marketplace upgrade staging directory {}: {err}",
            staging_parent.display()
        )
    })?;
    let staged_dir = tempfile::Builder::new()
        .prefix("marketplace-upgrade-")
        .tempdir_in(&staging_parent)
        .map_err(|err| {
            format!(
                "failed to create temporary marketplace upgrade directory in {}: {err}",
                staging_parent.display()
            )
        })?;

    let activated_revision = acquire_git_revision(
        source,
        selected_ref.as_deref(),
        &remote_revision,
        &marketplace.sparse_paths,
        staged_dir.path(),
        MARKETPLACE_UPGRADE_GIT_TIMEOUT,
    )?;
    let marketplace_name = validate_marketplace_root(staged_dir.path())
        .map_err(|err| format!("failed to validate upgraded marketplace root: {err}"))?;
    if marketplace_name != marketplace.name {
        return Err(format!(
            "upgraded marketplace name `{marketplace_name}` does not match configured marketplace `{}`",
            marketplace.name
        ));
    }
    write_installed_marketplace_metadata(
        staged_dir.path(),
        source,
        ref_name,
        &marketplace.sparse_paths,
        &activated_revision,
    )?;

    Ok(PreparedMarketplaceUpgrade {
        observed_metadata,
        remote_revision,
        staged: Some((staged_dir, activated_revision)),
    })
}

fn valid_marketplace_name(destination: &Path, marketplace: &ConfiguredGitMarketplace) -> bool {
    validate_marketplace_root(destination)
        .is_ok_and(|marketplace_name| marketplace_name == marketplace.name)
}

fn ensure_installed_marketplace_source(
    destination: &Path,
    marketplace: &ConfiguredGitMarketplace,
) -> Result<(), String> {
    let (source, ref_name) = marketplace.git_source();
    if let Some(installed_source) = installed_marketplace_source_identity(destination)?
        && installed_source
            != activation::git_source_identity(source, ref_name, &marketplace.sparse_paths)?
    {
        return Err(format!(
            "marketplace `{}` is installed from a different source/ref; remove it before changing its source",
            marketplace.name
        ));
    }
    Ok(())
}

fn publish_marketplace_upgrade(
    codex_home: &Path,
    install_root: &Path,
    marketplace: &ConfiguredGitMarketplace,
    reload_config: &ConfigLayerReload,
    base_config: &AbsolutePathBuf,
    record_in_base_config: bool,
    prepared: PreparedMarketplaceUpgrade,
) -> Result<Option<AbsolutePathBuf>, String> {
    let _operation = try_lock_marketplace_operation(codex_home, &marketplace.name)
        .map_err(|err| format!("marketplace operation is busy or unavailable: {err}"))?;
    ensure_configured_git_marketplace_unchanged(
        reload_config,
        marketplace,
        base_config,
        record_in_base_config,
    )?;
    let destination = install_root.join(&marketplace.name);
    ensure_installed_marketplace_source(&destination, marketplace)?;
    let candidate_revision = prepared.staged.as_ref().map_or(
        prepared.remote_revision.as_str(),
        |(_, revision)| revision.as_str(),
    );
    if valid_marketplace_name(&destination, marketplace)
        && installed_marketplace_metadata_matches(&destination, marketplace, candidate_revision)
    {
        return Ok(None);
    }
    let changed = || format!(
        "installed marketplace `{}` changed while auto-upgrade was in flight; retry the request",
        marketplace.name
    );
    // A profile's configured last_revision need not change when another
    // writer publishes a newer checkout. Compare installed metadata as well
    // to avoid overwriting a concurrent update with a stale prepared checkout.
    if read_installed_marketplace_metadata(&destination)? != prepared.observed_metadata {
        return Err(changed());
    }
    let (staged_dir, activated_revision) = prepared.staged.ok_or_else(changed)?;
    let (source, ref_name) = marketplace.git_source();

    let last_updated = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let update = MarketplaceConfigUpdate {
        last_updated: &last_updated,
        last_revision: Some(&activated_revision),
        source_type: "git",
        source,
        ref_name,
        sparse_paths: &marketplace.sparse_paths,
    };
    activate_marketplace_root(&destination, &marketplace.name, staged_dir, || {
        ensure_configured_git_marketplace_unchanged(
            reload_config,
            marketplace,
            base_config,
            record_in_base_config,
        )?;
        // Profiles and non-user layers own their source settings. The installed
        // metadata above already records the revision without creating a user override.
        if !record_in_base_config {
            return Ok(());
        }
        record_user_marketplace(codex_home, &marketplace.name, &update).map_err(|err| {
            format!(
                "failed to record upgraded marketplace `{}` in user config.toml: {err}",
                marketplace.name
            )
        })
    })?;

    AbsolutePathBuf::try_from(destination)
        .map(Some)
        .map_err(|err| format!("upgraded marketplace path is not absolute: {err}"))
}

impl ConfiguredGitMarketplace {
    fn git_source(&self) -> (&str, Option<&str>) {
        match &self.source {
            MarketplaceSource::Git { url, ref_name } => (url, ref_name.as_deref()),
            MarketplaceSource::Local { .. } => {
                unreachable!("configured Git marketplace must contain a canonical Git source")
            }
        }
    }
}
fn ensure_configured_git_marketplace_unchanged(
    reload_config: &ConfigLayerReload,
    expected: &ConfiguredGitMarketplace,
    base_config: &AbsolutePathBuf,
    record_in_base_config: bool,
) -> Result<(), String> {
    let current = read_configured_git_marketplace(reload_config, &expected.name, base_config)?;
    match current {
        Some((current, currently_in_base_config))
            if current == *expected && currently_in_base_config == record_in_base_config =>
        {
            Ok(())
        }
        Some(_) => Err(format!(
            "configured marketplace `{}` changed while auto-upgrade was in flight",
            expected.name
        )),
        None => Err(format!(
            "configured marketplace `{}` was removed or is no longer a Git marketplace",
            expected.name
        )),
    }
}

fn read_configured_git_marketplace(
    reload_config: &ConfigLayerReload,
    marketplace_name: &str,
    base_config: &AbsolutePathBuf,
) -> Result<Option<(ConfiguredGitMarketplace, bool)>, String> {
    let stack = reload_config()
        .map_err(|err| format!("failed to reload config while checking marketplace upgrade: {err}"))?;
    let config = stack.effective_config();
    let Some(marketplace) = config
        .get("marketplaces")
        .and_then(toml::Value::as_table)
        .and_then(|marketplaces| marketplaces.get(marketplace_name))
    else {
        return Ok(None);
    };
    let marketplace = parse_configured_git_marketplace(marketplace_name, marketplace)?;
    if let Some(marketplace) = &marketplace {
        MarketplacePolicy::from_requirements(stack.requirements()).validate_source(&marketplace.source)?;
    }
    Ok(marketplace.map(|marketplace| {
        let record_in_base_config =
            marketplace_is_base_config_entry(&stack, base_config, marketplace_name);
        (marketplace, record_in_base_config)
    }))
}
