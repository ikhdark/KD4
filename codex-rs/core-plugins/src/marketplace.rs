use crate::installed_marketplaces::MarketplacePublicationReadBudget;
use crate::installed_marketplaces::configured_marketplace_entries;
use crate::installed_marketplaces::marketplace_install_root;
use crate::installed_marketplaces::resolve_configured_marketplace_root;
use crate::installed_marketplaces::with_marketplace_publication_read;
use crate::manifest::PluginManifestInterface;
use crate::manifest::load_plugin_manifest_at_path;
use crate::manifest::parse_plugin_manifest_value;
use crate::marketplace_add::normalize_git_url;
use crate::marketplace_add::normalize_github_shorthand_url;
use codex_app_server_protocol::PluginAuthPolicy;
use codex_app_server_protocol::PluginInstallPolicy;
use codex_config::ConfigLayerStack;
use codex_git_utils::get_git_repo_root;
use codex_plugin::PluginId;
use codex_plugin::PluginIdError;
use codex_protocol::protocol::Product;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde::Deserialize;
use serde_json::Map as JsonMap;
use serde_json::Value as JsonValue;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::io;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use tracing::warn;

const MARKETPLACE_MANIFEST_RELATIVE_PATHS: &[&str] = &[
    ".agents/plugins/marketplace.json",
    ".agents/plugins/api_marketplace.json",
    ".claude-plugin/marketplace.json",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedMarketplacePlugin {
    pub plugin_id: PluginId,
    pub source: MarketplacePluginSource,
    pub policy: MarketplacePluginPolicy,
    pub interface: Option<PluginManifestInterface>,
    pub manifest: Option<crate::manifest::PluginManifest>,
    pub manifest_fallback: MarketplacePluginManifestFallback,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Marketplace {
    pub name: String,
    pub path: AbsolutePathBuf,
    pub(crate) source_identity: String,
    pub interface: Option<MarketplaceInterface>,
    pub plugins: Vec<MarketplacePlugin>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketplaceListError {
    pub path: AbsolutePathBuf,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MarketplaceListOutcome {
    pub marketplaces: Vec<Marketplace>,
    pub errors: Vec<MarketplaceListError>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketplaceInterface {
    pub display_name: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MarketplacePluginManifestFallback(Arc<MarketplacePluginManifestFallbackData>);

#[derive(Debug)]
struct MarketplacePluginManifestFallbackData {
    manifest: JsonValue,
    contents: OnceLock<String>,
    has_metadata: bool,
}

impl PartialEq for MarketplacePluginManifestFallback {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
            || (self.0.has_metadata == other.0.has_metadata && self.contents() == other.contents())
    }
}

impl Eq for MarketplacePluginManifestFallback {}

impl MarketplacePluginManifestFallback {
    pub fn contents(&self) -> &str {
        self.0.contents.get_or_init(|| {
            serde_json::to_string_pretty(&self.0.manifest).unwrap_or_else(|_| {
                let name = self
                    .0
                    .manifest
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                format!(r#"{{"name":"{name}"}}"#)
            })
        })
    }

    fn has_metadata(&self) -> bool {
        self.0.has_metadata
    }

    pub(crate) fn contents_if_has_metadata(&self) -> Option<&str> {
        self.has_metadata().then(|| self.contents())
    }

    pub(crate) fn parse_for_plugin_root(
        &self,
        plugin_root: &Path,
    ) -> Option<crate::manifest::PluginManifest> {
        parse_plugin_manifest_value(
            plugin_root,
            &fallback_plugin_manifest_path(plugin_root),
            &self.0.manifest,
        )
        .ok()
    }

    fn parse_for_listing(&self) -> Option<crate::manifest::PluginManifest> {
        // Materialized sources have no plugin root before install. Interpret the parsed catalog
        // metadata against a host-native synthetic root, then omit path-bearing fields.
        let plugin_root = Path::new(if cfg!(windows) { r"C:\" } else { "/" });
        let mut manifest = self.parse_for_plugin_root(plugin_root)?;
        manifest.paths = crate::manifest::PluginManifestPaths {
            skills: Vec::new(),
            mcp_servers: None,
            apps: None,
            hooks: None,
        };
        if let Some(interface) = manifest.interface.as_mut() {
            interface.composer_icon = None;
            interface.logo = None;
            interface.logo_dark = None;
            interface.screenshots.clear();
        }
        Some(manifest)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketplacePlugin {
    pub name: String,
    pub local_version: Option<String>,
    pub source: MarketplacePluginSource,
    pub policy: MarketplacePluginPolicy,
    pub interface: Option<PluginManifestInterface>,
    pub keywords: Vec<String>,
    pub manifest_fallback: Option<MarketplacePluginManifestFallback>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MarketplacePluginSource {
    Local {
        path: AbsolutePathBuf,
    },
    Git {
        url: String,
        path: Option<String>,
        ref_name: Option<String>,
        sha: Option<String>,
    },
    Npm {
        package: String,
        version: Option<String>,
        registry: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NpmPackageScope {
    Scoped,
    Unscoped,
}

impl MarketplacePluginSource {
    pub(crate) fn is_install_materialized(&self) -> bool {
        matches!(self, Self::Git { .. } | Self::Npm { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketplacePluginPolicy {
    pub installation: MarketplacePluginInstallPolicy,
    pub authentication: MarketplacePluginAuthPolicy,
    // Enforced when listing marketplace plugins and by the plugin manager's
    // install, sync and load paths.
    pub products: Option<Vec<Product>>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub enum MarketplacePluginInstallPolicy {
    #[serde(rename = "NOT_AVAILABLE")]
    NotAvailable,
    #[default]
    #[serde(rename = "AVAILABLE")]
    Available,
    #[serde(rename = "INSTALLED_BY_DEFAULT")]
    InstalledByDefault,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub enum MarketplacePluginAuthPolicy {
    #[default]
    #[serde(rename = "ON_INSTALL")]
    OnInstall,
    #[serde(rename = "ON_USE")]
    OnUse,
}

impl From<MarketplacePluginInstallPolicy> for PluginInstallPolicy {
    fn from(value: MarketplacePluginInstallPolicy) -> Self {
        match value {
            MarketplacePluginInstallPolicy::NotAvailable => Self::NotAvailable,
            MarketplacePluginInstallPolicy::Available => Self::Available,
            MarketplacePluginInstallPolicy::InstalledByDefault => Self::InstalledByDefault,
        }
    }
}

impl From<MarketplacePluginAuthPolicy> for PluginAuthPolicy {
    fn from(value: MarketplacePluginAuthPolicy) -> Self {
        match value {
            MarketplacePluginAuthPolicy::OnInstall => Self::OnInstall,
            MarketplacePluginAuthPolicy::OnUse => Self::OnUse,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MarketplaceError {
    #[error("{context}: {source}")]
    Io {
        context: &'static str,
        #[source]
        source: io::Error,
    },

    #[error("marketplace file `{path}` does not exist")]
    MarketplaceNotFound { path: PathBuf },

    #[error("invalid marketplace file `{path}`: {message}")]
    InvalidMarketplaceFile { path: PathBuf, message: String },

    #[error("plugin `{plugin_name}` was not found in marketplace `{marketplace_name}`")]
    PluginNotFound {
        plugin_name: String,
        marketplace_name: String,
    },

    #[error(
        "plugin `{plugin_name}` is not available for install in marketplace `{marketplace_name}`"
    )]
    PluginNotAvailable {
        plugin_name: String,
        marketplace_name: String,
    },

    #[error("plugins feature is disabled")]
    PluginsDisabled,

    #[error("{0}")]
    InvalidPlugin(String),
}

impl MarketplaceError {
    fn io(context: &'static str, source: io::Error) -> Self {
        Self::Io { context, source }
    }
}

pub fn find_marketplace_plugin(
    marketplace_path: &AbsolutePathBuf,
    plugin_name: &str,
) -> Result<ResolvedMarketplacePlugin, MarketplaceError> {
    let marketplace = load_raw_marketplace_manifest(marketplace_path)?;
    let marketplace_name = marketplace.name;
    let marketplace_name_for_not_found = marketplace_name.clone();
    for plugin in marketplace.plugins {
        if plugin.name != plugin_name {
            continue;
        }

        if let Some(plugin) =
            resolve_marketplace_plugin_entry(marketplace_path, &marketplace_name, plugin, /*include_metadata*/ true)?
        {
            return Ok(plugin);
        }
    }

    Err(MarketplaceError::PluginNotFound {
        plugin_name: plugin_name.to_string(),
        marketplace_name: marketplace_name_for_not_found,
    })
}

pub fn find_installable_marketplace_plugin(
    marketplace_path: &AbsolutePathBuf,
    plugin_name: &str,
    restriction_product: Option<Product>,
) -> Result<ResolvedMarketplacePlugin, MarketplaceError> {
    let resolved = find_marketplace_plugin(marketplace_path, plugin_name)?;
    let product_allowed = match resolved.policy.products.as_deref() {
        None => true,
        Some([]) => false,
        Some(products) => {
            restriction_product.is_some_and(|product| product.matches_product_restriction(products))
        }
    };
    if resolved.policy.installation == MarketplacePluginInstallPolicy::NotAvailable
        || !product_allowed
    {
        return Err(MarketplaceError::PluginNotAvailable {
            plugin_name: resolved.plugin_id.plugin_name().to_string(),
            marketplace_name: resolved.plugin_id.marketplace_name().to_string(),
        });
    }

    Ok(resolved)
}


pub(crate) fn home_dir() -> Option<PathBuf> {
    ["HOME", "USERPROFILE"]
        .into_iter()
        .filter_map(std::env::var_os)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .find(|path| path.is_absolute())
        .or_else(dirs::home_dir)
}

pub fn validate_marketplace_root(root: &Path) -> Result<String, MarketplaceError> {
    let Some(path) = find_marketplace_manifest_path(root) else {
        return Err(MarketplaceError::InvalidMarketplaceFile {
            path: root.to_path_buf(),
            message: "marketplace root does not contain a supported manifest".to_string(),
        });
    };
    let marketplace = load_raw_marketplace_manifest(&path)?;
    codex_plugin::validate_plugin_segment(&marketplace.name, "marketplace name")
        .map_err(MarketplaceError::InvalidPlugin)?;
    Ok(marketplace.name)
}

pub fn find_marketplace_manifest_path(root: &Path) -> Option<AbsolutePathBuf> {
    MARKETPLACE_MANIFEST_RELATIVE_PATHS
        .iter()
        .find_map(|relative_path| {
            let path = root.join(relative_path);
            if !path.is_file() {
                return None;
            }
            AbsolutePathBuf::try_from(path).ok()
        })
}

fn supported_marketplace_manifest_path(path: &Path) -> Option<AbsolutePathBuf> {
    if !path.is_file() {
        return None;
    }
    if !MARKETPLACE_MANIFEST_RELATIVE_PATHS
        .iter()
        .any(|relative_path| marketplace_root_from_layout(path, relative_path).is_some())
    {
        return None;
    }
    AbsolutePathBuf::try_from(path.to_path_buf()).ok()
}

fn invalid_marketplace_layout_error(path: &AbsolutePathBuf) -> MarketplaceError {
    MarketplaceError::InvalidMarketplaceFile {
        path: path.to_path_buf(),
        message: "marketplace file is not in a supported location".to_string(),
    }
}

fn marketplace_root_from_layout(marketplace_path: &Path, relative_path: &str) -> Option<PathBuf> {
    let mut current = marketplace_path;
    for component in Path::new(relative_path).components().rev() {
        let expected = match component {
            Component::Normal(expected) => expected,
            _ => return None,
        };
        if current.file_name() != Some(expected) {
            return None;
        }
        current = current.parent()?;
    }
    Some(current.to_path_buf())
}

pub fn load_marketplace(path: &AbsolutePathBuf) -> Result<Marketplace, MarketplaceError> {
    read_and_expand_marketplace(path, /*selected_plugin*/ None, /*declared_names*/ None)
}

/// Restricts resolution to matching declarations; catalog source identity is
/// still checked around the read, as it is for an unrestricted listing.
pub(crate) fn load_marketplace_for_plugin(
    path: &AbsolutePathBuf,
    plugin_name: &str,
) -> Result<Marketplace, MarketplaceError> {
    read_and_expand_marketplace(path, Some(plugin_name), /*declared_names*/ None)
}

pub(crate) fn load_marketplace_with_declared_names(
    path: &AbsolutePathBuf,
) -> Result<(Marketplace, Vec<String>), MarketplaceError> {
    let mut declared_names = Vec::new();
    let marketplace =
        read_and_expand_marketplace(path, /*selected_plugin*/ None, Some(&mut declared_names))?;
    Ok((marketplace, declared_names))
}

fn read_and_expand_marketplace(
    path: &AbsolutePathBuf,
    selected_plugin: Option<&str>,
    declared_names: Option<&mut Vec<String>>,
) -> Result<Marketplace, MarketplaceError> {
    let root = marketplace_root_dir(path)?;
    let source_identity = read_marketplace_source_identity(path, &root)?;
    let raw = load_raw_marketplace_manifest(path)?;
    if let Some(declared_names) = declared_names {
        // Refresh deletion decisions need the declared inventory, including unusable sources.
        declared_names.extend(raw.plugins.iter().map(|plugin| plugin.name.clone()));
    }
    expand_marketplace(path, &root, source_identity, raw, selected_plugin, MarketplaceListingMode::Full)
}

fn read_marketplace_source_identity(
    path: &AbsolutePathBuf,
    root: &AbsolutePathBuf,
) -> Result<String, MarketplaceError> {
    crate::installed_marketplaces::marketplace_source_identity(root.as_path()).map_err(|message| {
        MarketplaceError::InvalidMarketplaceFile { path: path.to_path_buf(), message }
    })
}

fn confirm_marketplace_source_identity(
    path: &AbsolutePathBuf,
    root: &AbsolutePathBuf,
    expected: &str,
) -> Result<(), MarketplaceError> {
    if read_marketplace_source_identity(path, root)? != expected {
        return Err(MarketplaceError::InvalidMarketplaceFile {
            path: path.to_path_buf(),
            message: "marketplace source changed during discovery; retry".to_string(),
        });
    }
    Ok(())
}

/// Display listings defer metadata for product-ineligible declarations. The
/// declaration still participates in first-source precedence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MarketplaceListingMode {
    Full,
    ProductFiltered(Option<Product>),
}

impl MarketplaceListingMode {
    pub(crate) fn includes_metadata(self, products: Option<&[Product]>) -> bool {
        match (self, products) {
            (Self::Full, _) | (_, None) => true,
            (Self::ProductFiltered(_), Some([])) => false,
            (Self::ProductFiltered(product), Some(products)) => product
                .is_some_and(|product| product.matches_product_restriction(products)),
        }
    }
}

fn expand_marketplace(
    path: &AbsolutePathBuf,
    root: &AbsolutePathBuf,
    source_identity: String,
    marketplace: RawMarketplaceManifest,
    selected_plugin: Option<&str>,
    mode: MarketplaceListingMode,
) -> Result<Marketplace, MarketplaceError> {
    let mut plugins = Vec::new();

    for plugin in marketplace.plugins {
        if selected_plugin.is_some_and(|name| name != plugin.name.as_str()) {
            continue;
        }
        let include_metadata = mode.includes_metadata(plugin.policy.products.as_deref());
        let plugin = match resolve_marketplace_plugin_entry(
            path, &marketplace.name, plugin, include_metadata,
        ) {
            Ok(Some(plugin)) => plugin,
            Ok(None) => continue,
            Err(MarketplaceError::InvalidPlugin(message)) => {
                warn!(
                    path = %path.display(),
                    marketplace = %marketplace.name,
                    error = %message,
                    "skipping invalid marketplace plugin"
                );
                continue;
            }
            Err(err) => return Err(err),
        };

        let manifest_fallback = plugin
            .manifest_fallback
            .has_metadata()
            .then_some(plugin.manifest_fallback);
        let local_version = plugin
            .manifest
            .as_ref()
            // Git/npm fallback metadata describes an advertised package, not a local checkout.
            .filter(|_| !plugin.source.is_install_materialized())
            .and_then(|manifest| manifest.version.clone());
        let keywords = plugin
            .manifest
            .map(|manifest| manifest.keywords)
            .unwrap_or_default();

        plugins.push(MarketplacePlugin {
            name: plugin.plugin_id.plugin_name().to_string(),
            local_version,
            source: plugin.source,
            policy: plugin.policy,
            interface: plugin.interface,
            keywords,
            manifest_fallback,
        });
    }

    confirm_marketplace_source_identity(path, root, &source_identity)?;
    Ok(Marketplace {
        name: marketplace.name,
        path: path.clone(),
        source_identity,
        interface: resolve_marketplace_interface(marketplace.interface),
        plugins,
    })
}

#[doc(hidden)]
pub fn list_marketplaces_with_home(
    additional_roots: &[AbsolutePathBuf],
    home_dir: Option<&Path>,
) -> Result<MarketplaceListOutcome, MarketplaceError> {
    let mut outcome = MarketplaceListOutcome::default();

    for marketplace_path in discover_marketplace_paths_from_roots(additional_roots, home_dir) {
        let result = load_marketplace(&marketplace_path).map(Some);
        add_marketplace_listing_result(&mut outcome, marketplace_path, result);
    }

    Ok(outcome)
}

/// The configured-root facts captured by the listing's publication read.
#[derive(Debug)]
pub struct ConfiguredMarketplaceRootObservation {
    pub git_source_matches: bool,
    pub manifest_path: Option<AbsolutePathBuf>,
}

#[derive(Default)]
struct MarketplaceListingRoot {
    additional: bool,
    configured_local: bool,
    configured_git: Option<(String, toml::Value)>,
}

/// Request-local observations shared across scopes. Root selection and policy
/// admission still run for each scope.
#[derive(Default)]
pub(crate) struct MarketplaceDiscoveryCache {
    snapshots: Option<HashMap<AbsolutePathBuf, MarketplaceSourceSnapshot>>,
    publication_budget: MarketplacePublicationReadBudget,
}

impl MarketplaceDiscoveryCache {
    pub(crate) fn for_scope_count(scope_count: usize) -> Self {
        Self {
            snapshots: (scope_count > 1).then(HashMap::new),
            ..Self::default()
        }
    }
}

struct MarketplaceSourceSnapshot {
    source_identity: String,
    catalog: MarketplaceCatalogSnapshot,
}

enum MarketplaceCatalogSnapshot {
    Raw(RawMarketplaceManifest),
    Expanded(MarketplaceListingMode, Marketplace),
}

impl MarketplaceCatalogSnapshot {
    fn name(&self) -> &str {
        match self {
            Self::Raw(raw) => &raw.name,
            Self::Expanded(_, marketplace) => &marketplace.name,
        }
    }
}

struct MarketplaceListingRead {
    marketplace: Option<Marketplace>,
    snapshot: Option<MarketplaceSourceSnapshot>,
}

fn read_marketplace_listing(
    path: &AbsolutePathBuf,
    cached: Option<&MarketplaceSourceSnapshot>,
    save_snapshot: bool,
    mode: MarketplaceListingMode,
    include: &impl Fn(&AbsolutePathBuf, &str) -> bool,
) -> Result<MarketplaceListingRead, MarketplaceError> {
    let root = marketplace_root_dir(path)?;
    let source_identity = read_marketplace_source_identity(path, &root)?;
    let raw = if let Some(cached) = cached.filter(|cached| {
        cached.source_identity == source_identity
            && match &cached.catalog {
                MarketplaceCatalogSnapshot::Raw(_) => true,
                MarketplaceCatalogSnapshot::Expanded(cached_mode, _) => *cached_mode == mode,
            }
    })
    {
        if !include(path, cached.catalog.name()) {
            return Ok(MarketplaceListingRead {
                marketplace: None,
                snapshot: None,
            });
        }
        match &cached.catalog {
            MarketplaceCatalogSnapshot::Expanded(_, marketplace) => {
                return Ok(MarketplaceListingRead {
                    marketplace: Some(marketplace.clone()),
                    snapshot: None,
                });
            }
            MarketplaceCatalogSnapshot::Raw(raw) => raw.clone(),
        }
    } else {
        let raw = load_raw_marketplace_manifest(path)?;
        if !include(path, &raw.name) {
            confirm_marketplace_source_identity(path, &root, &source_identity)?;
            return Ok(MarketplaceListingRead {
                marketplace: None,
                snapshot: save_snapshot.then_some(MarketplaceSourceSnapshot {
                    source_identity,
                    catalog: MarketplaceCatalogSnapshot::Raw(raw),
                }),
            });
        }
        raw
    };

    let marketplace = expand_marketplace(
        path,
        &root,
        source_identity.clone(),
        raw,
        /*selected_plugin*/ None,
        mode,
    )?;
    let snapshot = save_snapshot.then(|| MarketplaceSourceSnapshot {
        source_identity,
        catalog: MarketplaceCatalogSnapshot::Expanded(mode, marketplace.clone()),
    });
    Ok(MarketplaceListingRead {
        marketplace: Some(marketplace),
        snapshot,
    })
}

pub(crate) fn list_configured_marketplaces_with_home(
    codex_home: &Path,
    config: &ConfigLayerStack,
    additional_roots: impl IntoIterator<Item = AbsolutePathBuf>,
    home_dir: Option<&Path>,
    include: impl Fn(&AbsolutePathBuf, &str) -> bool,
    mut observations: Option<&mut HashMap<AbsolutePathBuf, ConfiguredMarketplaceRootObservation>>,
    discover: bool,
    mode: MarketplaceListingMode,
    discovery_cache: &mut MarketplaceDiscoveryCache,
) -> MarketplaceListOutcome {
    let MarketplaceDiscoveryCache {
        snapshots,
        publication_budget,
    } = discovery_cache;
    let mut outcome = MarketplaceListOutcome::default();
    let mut seen = HashSet::new();
    let install_root = marketplace_install_root(codex_home);
    let mut roots = BTreeMap::<AbsolutePathBuf, MarketplaceListingRoot>::new();
    for root in additional_roots {
        roots.entry(root).or_default().additional = true;
    }
    for (name, marketplace) in configured_marketplace_entries(config, codex_home) {
        if marketplace.get("source_type").and_then(toml::Value::as_str) == Some("git") {
            // The path is known without looking at the checkout. Identity and
            // manifest probes must both be deferred until the publication read.
            if let Ok(root) = AbsolutePathBuf::try_from(install_root.join(&name)) {
                roots.entry(root).or_default().configured_git = Some((name, marketplace));
            }
        } else if let Some(root) =
            resolve_configured_marketplace_root(&name, &marketplace, &install_root)
            && let Ok(root) = AbsolutePathBuf::try_from(root)
        {
            roots.entry(root).or_default().configured_local = true;
        }
    }

    // Home precedes the sorted roots; duplicate manifest paths still use their
    // first occurrence, before applying the existing policy filter.
    let collect_observations = observations.is_some();
    let mut list_root = |root: &AbsolutePathBuf,
                         options: Option<&MarketplaceListingRoot>,
                         home: bool,
                         skip_root_manifest: bool| {
        let observe_configured = collect_observations && !skip_root_manifest;
        let read = || {
            let configured_local = options.is_some_and(|options| options.configured_local);
            let additional = options.is_some_and(|options| options.additional);
            let configured_git = options.and_then(|options| options.configured_git.as_ref());
            let check_git_source = observe_configured || (!home && !additional && !configured_local);
            let git_source_matches = check_git_source
                && configured_git.is_some_and(|(name, marketplace)| {
                    resolve_configured_marketplace_root(name, marketplace, &install_root).is_some()
                });
            let configured = configured_local || git_source_matches;
            let root_manifest = || find_marketplace_manifest_path(root.as_path());
            let observation = (observe_configured && configured).then(|| {
                ConfiguredMarketplaceRootObservation {
                    git_source_matches,
                    manifest_path: root_manifest(),
                }
            });
            let listing_path = if !discover {
                None
            } else if home || (configured && !additional) {
                observation.as_ref().map_or_else(root_manifest, |observation| {
                    observation.manifest_path.clone()
                })
            } else if additional {
                discover_marketplace_path_from_root_with_manifest(root, skip_root_manifest, || {
                    observation
                        .as_ref()
                        .map_or_else(root_manifest, |observation| observation.manifest_path.clone())
                })
            } else {
                None
            };
            let found_path = listing_path.is_some();
            let listing = listing_path.filter(|path| !seen.contains(path)).map(|path| {
                let cached = snapshots.as_ref().and_then(|snapshots| snapshots.get(&path));
                let result = read_marketplace_listing(&path, cached, snapshots.is_some(), mode, &include);
                (path, result)
            });
            (observation, found_path, listing)
        };
        let result = match marketplace_publication_name(root.as_path(), &install_root) {
            Some(name) => {
                with_marketplace_publication_read(&install_root, name, publication_budget, read)
            }
            None => Ok(read()),
        };
        // Commit only the final returned observation: lock-file creation can
        // cause the publication reader to discard and rerun its first read.
        match result {
            Ok((observation, found_path, listing)) => {
                if let Some(observation) = observation
                    && let Some(observations) = observations.as_deref_mut()
                {
                    observations.insert(root.clone(), observation);
                }
                if let Some((path, result)) = listing {
                    seen.insert(path.clone());
                    let result = result.map(|read| {
                        if let Some(snapshot) = read.snapshot
                            && let Some(snapshots) = snapshots.as_mut()
                        {
                            snapshots.insert(path.clone(), snapshot);
                        }
                        read.marketplace
                    });
                    add_marketplace_listing_result(&mut outcome, path, result);
                }
                found_path
            }
            Err(message) => {
                outcome.errors.push(MarketplaceListError {
                    path: root.clone(),
                    message,
                });
                true // Do not reprobe the same contended root through a second role.
            }
        }
        // Release before returning any listing to callers that may acquire an
        // operation lease (for example, installed-plugin cache refresh).
    };

    let pending_home_fallback = home_dir
        .and_then(|home| AbsolutePathBuf::try_from(home).ok())
        .and_then(|home| {
            let configured_home = collect_observations
                .then(|| roots.get(&home))
                .flatten()
                .filter(|options| options.configured_local || options.configured_git.is_some());
            let handled =
                list_root(&home, configured_home, /*home*/ true, /*skip_root_manifest*/ false);
            if configured_home.is_some_and(|options| !options.additional || handled) {
                roots.remove(&home);
                None
            } else {
                configured_home.is_some().then_some(home)
            }
        });
    for (root, options) in roots {
        // Keep additional-root fallbacks at their original sorted position.
        let skip_root_manifest = pending_home_fallback.as_ref() == Some(&root);
        list_root(&root, Some(&options), /*home*/ false, skip_root_manifest);
    }
    outcome
}

fn marketplace_publication_name<'a>(path: &'a Path, install_root: &Path) -> Option<&'a str> {
    let Component::Normal(name) = path.strip_prefix(install_root).ok()?.components().next()? else {
        return None;
    };
    let name = name.to_str()?;
    codex_plugin::validate_plugin_segment(name, "marketplace name").ok()?;
    Some(name)
}

fn add_marketplace_listing_result(
    outcome: &mut MarketplaceListOutcome,
    path: AbsolutePathBuf,
    result: Result<Option<Marketplace>, MarketplaceError>,
) {
    match result {
        Ok(Some(marketplace)) => outcome.marketplaces.push(marketplace),
        Ok(None) => {}
        Err(err) => {
            warn!(
                path = %path.display(),
                error = %err,
                "skipping marketplace that failed to load"
            );
            outcome.errors.push(MarketplaceListError {
                path,
                message: err.to_string(),
            });
        }
    }
}

fn discover_marketplace_paths_from_roots(
    additional_roots: &[AbsolutePathBuf],
    home_dir: Option<&Path>,
) -> Vec<AbsolutePathBuf> {
    let mut paths = Vec::new();
    let mut seen = HashSet::new();

    if let Some(home) = home_dir
        && let Some(path) = find_marketplace_manifest_path(home)
    {
        seen.insert(path.clone());
        paths.push(path);
    }

    for root in additional_roots {
        if let Some(path) = discover_marketplace_path_from_root(root)
            && seen.insert(path.clone())
        {
            paths.push(path);
        }
    }

    paths
}

fn discover_marketplace_path_from_root(root: &AbsolutePathBuf) -> Option<AbsolutePathBuf> {
    discover_marketplace_path_from_root_with_manifest(root, /*skip_root_manifest*/ false, || {
        find_marketplace_manifest_path(root.as_path())
    })
}

fn discover_marketplace_path_from_root_with_manifest(
    root: &AbsolutePathBuf,
    skip_root_manifest: bool,
    root_manifest: impl FnOnce() -> Option<AbsolutePathBuf>,
) -> Option<AbsolutePathBuf> {
    supported_marketplace_manifest_path(root.as_path())
        // Curated marketplaces can be downloaded over HTTP, not just via Git.
        .or_else(|| (!skip_root_manifest).then(root_manifest).flatten())
        .or_else(|| {
            let repo_root = get_git_repo_root(root.as_path())?;
            let repo_root = AbsolutePathBuf::try_from(repo_root).ok()?;
            if skip_root_manifest && &repo_root == root {
                return None;
            }
            find_marketplace_manifest_path(repo_root.as_path())
        })
}

fn load_raw_marketplace_manifest(
    path: &AbsolutePathBuf,
) -> Result<RawMarketplaceManifest, MarketplaceError> {
    let contents = crate::manifest::read_manifest_text(path.as_path()).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            MarketplaceError::MarketplaceNotFound {
                path: path.to_path_buf(),
            }
        } else {
            MarketplaceError::io("failed to read marketplace file", err)
        }
    })?;
    serde_json::from_str(&contents).map_err(|err| MarketplaceError::InvalidMarketplaceFile {
        path: path.to_path_buf(),
        message: err.to_string(),
    })
}

fn resolve_marketplace_plugin_entry(
    marketplace_path: &AbsolutePathBuf,
    marketplace_name: &str,
    plugin: RawMarketplaceManifestPlugin,
    include_metadata: bool,
) -> Result<Option<ResolvedMarketplacePlugin>, MarketplaceError> {
    let RawMarketplaceManifestPlugin {
        name,
        source,
        policy,
        category,
        manifest_fields,
    } = plugin;
    let Some(source) = resolve_supported_plugin_source(marketplace_path, &name, source) else {
        return Ok(None);
    };
    let plugin_id = PluginId::new(name.clone(), marketplace_name.to_string()).map_err(|err| match err {
        PluginIdError::Invalid(message) => MarketplaceError::InvalidPlugin(message),
    })?;
    let policy = MarketplacePluginPolicy {
        installation: policy.installation,
        authentication: policy.authentication,
        products: policy.products,
    };
    if !include_metadata {
        return Ok(Some(ResolvedMarketplacePlugin {
            plugin_id,
            source,
            policy,
            interface: None,
            manifest: None,
            manifest_fallback: marketplace_plugin_manifest_fallback(&name, None, JsonMap::new()),
        }));
    }

    let manifest_fallback =
        marketplace_plugin_manifest_fallback(&name, category.as_deref(), manifest_fields);

    let manifest = match &source {
        MarketplacePluginSource::Local { path } => {
            if let Some(manifest_path) = codex_plugin::find_plugin_manifest_path(path.as_path()) {
                load_plugin_manifest_at_path(path.as_path(), &manifest_path)
            } else if manifest_fallback.has_metadata() {
                manifest_fallback.parse_for_plugin_root(path.as_path())
            } else {
                None
            }
        }
        MarketplacePluginSource::Git { .. } | MarketplacePluginSource::Npm { .. }
            if manifest_fallback.has_metadata() =>
        {
            manifest_fallback.parse_for_listing()
        }
        MarketplacePluginSource::Git { .. } | MarketplacePluginSource::Npm { .. } => None,
    };
    let interface = plugin_interface_with_marketplace_category(
        manifest
            .as_ref()
            .and_then(|manifest| manifest.interface.clone()),
        category,
    );

    Ok(Some(ResolvedMarketplacePlugin {
        plugin_id,
        source,
        policy,
        interface,
        manifest,
        manifest_fallback,
    }))
}

fn resolve_supported_plugin_source(
    marketplace_path: &AbsolutePathBuf,
    plugin_name: &str,
    source: RawMarketplaceManifestPluginSource,
) -> Option<MarketplacePluginSource> {
    match source {
        RawMarketplaceManifestPluginSource::Unsupported(_) => {
            warn!(
                path = %marketplace_path.display(),
                plugin = plugin_name,
                "skipping marketplace plugin with unsupported source"
            );
            None
        }
        source => match resolve_plugin_source(marketplace_path, source) {
            Ok(source) => Some(source),
            Err(err) => {
                warn!(
                    path = %marketplace_path.display(),
                    plugin = plugin_name,
                    error = %err,
                    "skipping marketplace plugin that failed to resolve"
                );
                None
            }
        },
    }
}

fn resolve_plugin_source(
    marketplace_path: &AbsolutePathBuf,
    source: RawMarketplaceManifestPluginSource,
) -> Result<MarketplacePluginSource, MarketplaceError> {
    match source {
        RawMarketplaceManifestPluginSource::Path(path)
        | RawMarketplaceManifestPluginSource::Object(
            RawMarketplaceManifestPluginSourceObject::Local { path },
        ) => Ok(MarketplacePluginSource::Local {
            path: resolve_local_plugin_source_path(marketplace_path, &path)?,
        }),
        RawMarketplaceManifestPluginSource::Object(
            RawMarketplaceManifestPluginSourceObject::Url {
                url,
                path,
                ref_name,
                sha,
            },
        ) => Ok(MarketplacePluginSource::Git {
            url: normalize_git_plugin_source_url(marketplace_path, &url)?,
            path: path
                .as_deref()
                .map(|path| normalize_remote_plugin_subdir(marketplace_path, path))
                .transpose()?,
            ref_name: normalize_optional_git_selector(&ref_name),
            sha: normalize_optional_git_selector(&sha),
        }),
        RawMarketplaceManifestPluginSource::Object(
            RawMarketplaceManifestPluginSourceObject::GitSubdir {
                url,
                path,
                ref_name,
                sha,
            },
        ) => Ok(MarketplacePluginSource::Git {
            url: normalize_git_plugin_source_url(marketplace_path, &url)?,
            path: Some(normalize_remote_plugin_subdir(marketplace_path, &path)?),
            ref_name: normalize_optional_git_selector(&ref_name),
            sha: normalize_optional_git_selector(&sha),
        }),
        RawMarketplaceManifestPluginSource::Object(
            RawMarketplaceManifestPluginSourceObject::Npm {
                package,
                version,
                registry,
            },
        ) => Ok(MarketplacePluginSource::Npm {
            package: normalize_npm_package(marketplace_path, &package)?,
            version: normalize_optional_npm_version(marketplace_path, version)?,
            registry: normalize_optional_npm_registry(marketplace_path, registry)?,
        }),
        RawMarketplaceManifestPluginSource::Unsupported(_) => {
            unreachable!("unsupported plugin sources should be filtered before resolution")
        }
    }
}

fn resolve_local_plugin_source_path(
    marketplace_path: &AbsolutePathBuf,
    path: &str,
) -> Result<AbsolutePathBuf, MarketplaceError> {
    match path {
        "" => {
            return Err(MarketplaceError::InvalidMarketplaceFile {
                path: marketplace_path.to_path_buf(),
                message: "local plugin source path must not be empty".to_string(),
            });
        }
        "." | "./" => return marketplace_root_dir(marketplace_path),
        _ => {}
    }

    // Non-root local sources must keep the explicit `./` prefix and remain normalized.
    let Some(relative_path) = path.strip_prefix("./") else {
        return Err(MarketplaceError::InvalidMarketplaceFile {
            path: marketplace_path.to_path_buf(),
            message: "local plugin source path must start with `./`".to_string(),
        });
    };

    let relative_source_path = Path::new(relative_path);
    if relative_source_path
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(MarketplaceError::InvalidMarketplaceFile {
            path: marketplace_path.to_path_buf(),
            message: "local plugin source path must stay within the marketplace root".to_string(),
        });
    }

    // `marketplace.json` lives under a supported marketplace layout beneath `<root>`,
    // but local plugin paths are resolved relative to `<root>`.
    Ok(marketplace_root_dir(marketplace_path)?.join(relative_source_path))
}

fn normalize_remote_plugin_subdir(
    marketplace_path: &AbsolutePathBuf,
    path: &str,
) -> Result<String, MarketplaceError> {
    let path = path.trim();
    let path = path.strip_prefix("./").unwrap_or(path);
    if path.is_empty() {
        return Err(MarketplaceError::InvalidMarketplaceFile {
            path: marketplace_path.to_path_buf(),
            message: "git plugin source path must not be empty".to_string(),
        });
    }
    let relative_path = Path::new(path);
    if relative_path
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(MarketplaceError::InvalidMarketplaceFile {
            path: marketplace_path.to_path_buf(),
            message: "git plugin source path must stay within the repository root".to_string(),
        });
    }
    Ok(path.to_string())
}

fn normalize_git_plugin_source_url(
    marketplace_path: &AbsolutePathBuf,
    url: &str,
) -> Result<String, MarketplaceError> {
    let url = url.trim();
    if url.is_empty() {
        return Err(MarketplaceError::InvalidMarketplaceFile {
            path: marketplace_path.to_path_buf(),
            message: "git plugin source url must not be empty".to_string(),
        });
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        return Ok(normalize_git_url(url));
    }
    if url.starts_with("./")
        || url.starts_with("../")
        || url.starts_with(".\\")
        || url.starts_with("..\\")
    {
        return normalize_relative_git_plugin_source_url(marketplace_path, url);
    }
    if url.starts_with("file://") || url.starts_with('/') {
        return Ok(url.to_string());
    }
    if url.starts_with("ssh://") || url.starts_with("git@") && url.contains(':') {
        return Ok(url.to_string());
    }
    if let Some(url) = normalize_github_shorthand_url(url) {
        return Ok(url);
    }

    Err(MarketplaceError::InvalidMarketplaceFile {
        path: marketplace_path.to_path_buf(),
        message: format!("invalid git plugin source url: {url}"),
    })
}

fn normalize_relative_git_plugin_source_url(
    marketplace_path: &AbsolutePathBuf,
    url: &str,
) -> Result<String, MarketplaceError> {
    let mut normalized = marketplace_root_dir(marketplace_path)?
        .as_path()
        .to_path_buf();
    for segment in url.split(['/', '\\']) {
        match segment {
            "" | "." => {}
            ".." => {
                return Err(MarketplaceError::InvalidMarketplaceFile {
                    path: marketplace_path.to_path_buf(),
                    message: "relative git plugin source url must stay within the marketplace root"
                        .to_string(),
                });
            }
            // Pushed alone, a `C:` or `C:name` segment is a drive prefix and
            // would replace the marketplace root instead of extending it.
            segment
                if !matches!(
                    Path::new(segment).components().collect::<Vec<_>>().as_slice(),
                    [std::path::Component::Normal(_)]
                ) =>
            {
                return Err(MarketplaceError::InvalidMarketplaceFile {
                    path: marketplace_path.to_path_buf(),
                    message: "relative git plugin source url must stay within the marketplace root"
                        .to_string(),
                });
            }
            segment => normalized.push(segment),
        }
    }
    Ok(normalized.display().to_string())
}

fn normalize_optional_git_selector(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn normalize_npm_package(
    marketplace_path: &AbsolutePathBuf,
    package: &str,
) -> Result<String, MarketplaceError> {
    let package = package.trim();
    let package_scope = if package.starts_with('@') {
        NpmPackageScope::Scoped
    } else {
        NpmPackageScope::Unscoped
    };
    let segments = if let Some(scoped_package) = package.strip_prefix('@') {
        scoped_package.split('/').collect::<Vec<_>>()
    } else {
        package.split('/').collect::<Vec<_>>()
    };
    let expected_segments = match package_scope {
        NpmPackageScope::Scoped => 2,
        NpmPackageScope::Unscoped => 1,
    };
    if package.is_empty()
        || segments.len() != expected_segments
        || segments
            .iter()
            .any(|segment| !is_valid_npm_package_segment(segment, package_scope))
    {
        return Err(MarketplaceError::InvalidMarketplaceFile {
            path: marketplace_path.to_path_buf(),
            message: format!("invalid npm plugin source package: {package}"),
        });
    }
    Ok(package.to_string())
}

fn is_valid_npm_package_segment(segment: &str, package_scope: NpmPackageScope) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && (package_scope == NpmPackageScope::Scoped
            || !matches!(segment.chars().next(), Some('.' | '_')))
        && segment
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
}

fn normalize_optional_npm_version(
    marketplace_path: &AbsolutePathBuf,
    version: Option<String>,
) -> Result<Option<String>, MarketplaceError> {
    let Some(version) = normalize_optional_npm_source_field(marketplace_path, version, "version")?
    else {
        return Ok(None);
    };
    if !is_registry_npm_version_selector(&version) {
        return Err(MarketplaceError::InvalidMarketplaceFile {
            path: marketplace_path.to_path_buf(),
            message: format!("npm plugin source version must use the registry: {version}"),
        });
    }
    Ok(Some(version))
}

fn is_registry_npm_version_selector(version: &str) -> bool {
    version != "." && version != ".." && !version.chars().any(|ch| matches!(ch, '/' | '\\' | ':'))
}

fn normalize_optional_npm_registry(
    marketplace_path: &AbsolutePathBuf,
    registry: Option<String>,
) -> Result<Option<String>, MarketplaceError> {
    let Some(registry) =
        normalize_optional_npm_source_field(marketplace_path, registry, "registry")?
    else {
        return Ok(None);
    };
    let parsed =
        url::Url::parse(&registry).map_err(|_| MarketplaceError::InvalidMarketplaceFile {
            path: marketplace_path.to_path_buf(),
            message: format!("invalid npm plugin source registry: {registry}"),
        })?;
    if parsed.scheme() != "https"
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(MarketplaceError::InvalidMarketplaceFile {
            path: marketplace_path.to_path_buf(),
            message: format!("invalid npm plugin source registry: {registry}"),
        });
    }
    Ok(Some(parsed.to_string()))
}

fn normalize_optional_npm_source_field(
    marketplace_path: &AbsolutePathBuf,
    value: Option<String>,
    field: &str,
) -> Result<Option<String>, MarketplaceError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let value = value.trim();
    if value.is_empty() {
        return Err(MarketplaceError::InvalidMarketplaceFile {
            path: marketplace_path.to_path_buf(),
            message: format!("npm plugin source {field} must not be empty"),
        });
    }
    Ok(Some(value.to_string()))
}

pub fn plugin_interface_with_marketplace_category(
    mut interface: Option<PluginManifestInterface>,
    category: Option<String>,
) -> Option<PluginManifestInterface> {
    if let Some(category) = category {
        // Marketplace taxonomy wins when both sources provide a category.
        interface
            .get_or_insert_with(PluginManifestInterface::default)
            .category = Some(category);
    }
    interface
}

#[doc(hidden)]
pub fn marketplace_root_dir(
    marketplace_path: &AbsolutePathBuf,
) -> Result<AbsolutePathBuf, MarketplaceError> {
    for relative_path in MARKETPLACE_MANIFEST_RELATIVE_PATHS {
        if let Some(marketplace_root) =
            marketplace_root_from_layout(marketplace_path.as_path(), relative_path)
        {
            return AbsolutePathBuf::try_from(marketplace_root)
                .map_err(|_| invalid_marketplace_layout_error(marketplace_path));
        }
    }

    Err(invalid_marketplace_layout_error(marketplace_path))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMarketplaceManifest {
    name: String,
    #[serde(default)]
    interface: Option<RawMarketplaceManifestInterface>,
    plugins: Vec<RawMarketplaceManifestPlugin>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMarketplaceManifestInterface {
    #[serde(default)]
    display_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMarketplaceManifestPlugin {
    name: String,
    source: RawMarketplaceManifestPluginSource,
    #[serde(default)]
    policy: RawMarketplaceManifestPluginPolicy,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    #[serde(flatten)]
    manifest_fields: JsonMap<String, JsonValue>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMarketplaceManifestPluginPolicy {
    #[serde(default)]
    installation: MarketplacePluginInstallPolicy,
    #[serde(default)]
    authentication: MarketplacePluginAuthPolicy,
    products: Option<Vec<Product>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum RawMarketplaceManifestPluginSource {
    Path(String),
    Object(RawMarketplaceManifestPluginSourceObject),
    #[allow(dead_code)]
    Unsupported(JsonValue),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "source", rename_all = "lowercase")]
enum RawMarketplaceManifestPluginSourceObject {
    Local {
        path: String,
    },
    Url {
        url: String,
        path: Option<String>,
        #[serde(rename = "ref")]
        ref_name: Option<String>,
        sha: Option<String>,
    },
    #[serde(rename = "git-subdir")]
    GitSubdir {
        url: String,
        path: String,
        #[serde(rename = "ref")]
        ref_name: Option<String>,
        sha: Option<String>,
    },
    Npm {
        package: String,
        version: Option<String>,
        registry: Option<String>,
    },
}

fn resolve_marketplace_interface(
    interface: Option<RawMarketplaceManifestInterface>,
) -> Option<MarketplaceInterface> {
    let interface = interface?;
    if interface.display_name.is_some() {
        Some(MarketplaceInterface {
            display_name: interface.display_name,
        })
    } else {
        None
    }
}

fn fallback_plugin_manifest_path(plugin_root: &Path) -> PathBuf {
    plugin_root.join(".codex-plugin/plugin.json")
}

fn marketplace_plugin_manifest_fallback(
    name: &str,
    category: Option<&str>,
    mut manifest: JsonMap<String, JsonValue>,
) -> MarketplacePluginManifestFallback {
    let has_metadata = !manifest.is_empty() || category.is_some();
    let interface = plugin_manifest_interface(&manifest, category);
    manifest.insert("name".to_string(), JsonValue::String(name.to_string()));
    if let Some(category) = category {
        manifest.insert(
            "category".to_string(),
            JsonValue::String(category.to_string()),
        );
    }
    if let Some(interface) = interface {
        manifest.insert("interface".to_string(), interface);
    }

    MarketplacePluginManifestFallback(Arc::new(MarketplacePluginManifestFallbackData {
        manifest: JsonValue::Object(manifest),
        contents: OnceLock::new(),
        has_metadata,
    }))
}

fn plugin_manifest_interface(
    fields: &JsonMap<String, JsonValue>,
    category: Option<&str>,
) -> Option<JsonValue> {
    let mut interface = fields
        .get("interface")
        .and_then(JsonValue::as_object)
        .cloned()
        .unwrap_or_default();

    if !interface.contains_key("displayName")
        && let Some(display_name) = fields.get("displayName").and_then(JsonValue::as_str)
    {
        interface.insert(
            "displayName".to_string(),
            JsonValue::String(display_name.to_string()),
        );
    }
    if !interface.contains_key("developerName")
        && let Some(author_name) = fields
            .get("author")
            .and_then(|author| author.get("name"))
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    {
        interface.insert(
            "developerName".to_string(),
            JsonValue::String(author_name.to_string()),
        );
    }
    if !interface.contains_key("websiteUrl")
        && !interface.contains_key("websiteURL")
        && let Some(homepage) = fields.get("homepage").and_then(JsonValue::as_str)
    {
        interface.insert(
            "websiteUrl".to_string(),
            JsonValue::String(homepage.to_string()),
        );
    }
    if let Some(category) = category.map(str::trim).filter(|value| !value.is_empty()) {
        interface.insert(
            "category".to_string(),
            JsonValue::String(category.to_string()),
        );
    }

    (!interface.is_empty()).then_some(JsonValue::Object(interface))
}
