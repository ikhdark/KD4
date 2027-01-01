//! Resolving the entries of a marketplace catalog.

use crate::manifest::PluginManifestInterface;
use crate::manifest::load_plugin_manifest_at_path;
use codex_app_server_protocol_types::PluginAuthPolicy;
use codex_app_server_protocol_types::PluginInstallPolicy;
use codex_plugin::PluginId;
use codex_plugin::PluginIdError;
use codex_protocol::protocol::Product;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde::Deserialize;
use serde_json::Map as JsonMap;
use serde_json::Value as JsonValue;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use tracing::warn;

mod discovery;
pub(super) mod git;
mod layout;
mod manifest_fallback;
mod source;

pub use discovery::ConfiguredMarketplaceRootObservation;
pub(crate) use discovery::MarketplaceDiscoveryCache;
pub(crate) use discovery::list_configured_marketplaces_with_home;
pub(crate) use discovery::list_marketplaces_from_roots;
use source::RawMarketplaceManifestPluginSource;
use source::resolve_supported_plugin_source;
pub use layout::find_marketplace_manifest_path;
pub use layout::marketplace_root_dir;
pub use manifest_fallback::MarketplacePluginManifestFallback;
use layout::supported_marketplace_manifest_path;
use manifest_fallback::marketplace_plugin_manifest_fallback;

pub const MARKETPLACE_MANIFEST_MISSING: &str =
    "marketplace root does not contain a supported manifest";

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
    pub unusable_plugins: Vec<UnusableMarketplacePlugin>,
}

/// An entry that the marketplace declares but that this build cannot offer. The
/// other entries of the same marketplace stay usable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnusableMarketplacePlugin {
    pub name: Option<String>,
    pub reason: String,
}

impl std::fmt::Display for UnusableMarketplacePlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.name {
            Some(name) => write!(f, "plugin `{name}` cannot be offered: {}", self.reason),
            None => write!(f, "a plugin without a name cannot be offered: {}", self.reason),
        }
    }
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

    /// What was read does not belong together any more. A new attempt may succeed.
    #[error("marketplace file `{path}` keeps changing while it is read")]
    SourceChanged { path: PathBuf },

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

    #[error("{0}")]
    InvalidPlugin(String),
}

pub fn find_marketplace_plugin(
    marketplace_path: &AbsolutePathBuf,
    plugin_name: &str,
) -> Result<ResolvedMarketplacePlugin, MarketplaceError> {
    let marketplace = load_raw_marketplace_manifest(marketplace_path)?;
    let marketplace_name = marketplace.name;
    let mut unusable = marketplace.unusable;
    for plugin in marketplace.plugins {
        if plugin.name != plugin_name {
            continue;
        }

        match resolve_marketplace_plugin_entry(
            marketplace_path,
            (&marketplace_name, marketplace.plugin_root.as_deref()),
            plugin,
            /*include_metadata*/ true,
        )? {
            Ok(plugin) => return Ok(plugin),
            Err(entry) => unusable.push(entry),
        }
    }

    // Declared, but not usable by this build: say why instead of "not found".
    match unusable.into_iter().find(|entry| entry.name.as_deref() == Some(plugin_name)) {
        Some(entry) => Err(MarketplaceError::InvalidPlugin(format!(
            "{entry} (marketplace `{marketplace_name}`)"
        ))),
        None => Err(MarketplaceError::PluginNotFound {
            plugin_name: plugin_name.to_string(),
            marketplace_name,
        }),
    }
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
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(dirs::home_dir)
}

pub fn validate_marketplace_root(root: &Path) -> Result<String, MarketplaceError> {
    let Some(path) = find_marketplace_manifest_path(root) else {
        return Err(MarketplaceError::InvalidMarketplaceFile {
            path: root.to_path_buf(),
            message: MARKETPLACE_MANIFEST_MISSING.to_string(),
        });
    };
    let marketplace = load_raw_marketplace_manifest(&path)?;
    codex_plugin::validate_plugin_segment(&marketplace.name, "marketplace name")
        .map_err(MarketplaceError::InvalidPlugin)?;
    Ok(marketplace.name)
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

/// Starts over once if the marketplace changed between two reads of one attempt.
pub(crate) fn restart_if_changed<T>(
    mut attempt: impl FnMut() -> Result<T, MarketplaceError>,
) -> Result<T, MarketplaceError> {
    match attempt() {
        Err(MarketplaceError::SourceChanged { .. }) => attempt(),
        result => result,
    }
}

fn read_and_expand_marketplace(
    path: &AbsolutePathBuf,
    selected_plugin: Option<&str>,
    mut declared_names: Option<&mut Vec<String>>,
) -> Result<Marketplace, MarketplaceError> {
    restart_if_changed(|| {
        read_and_expand_marketplace_once(path, selected_plugin, declared_names.as_deref_mut())
    })
}

fn read_and_expand_marketplace_once(
    path: &AbsolutePathBuf,
    selected_plugin: Option<&str>,
    declared_names: Option<&mut Vec<String>>,
) -> Result<Marketplace, MarketplaceError> {
    let root = marketplace_root_dir(path)?;
    let source_identity = read_marketplace_source_identity(path, &root)?;
    let raw = load_raw_marketplace_manifest(path)?;
    if let Some(declared_names) = declared_names {
        // Refresh deletion decisions need the declared inventory, including unusable entries.
        declared_names.clear();
        declared_names.extend(raw.plugins.iter().map(|plugin| plugin.name.clone()));
        declared_names.extend(raw.unusable.iter().filter_map(|entry| entry.name.clone()));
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
        return Err(MarketplaceError::SourceChanged { path: path.to_path_buf() });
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
    let mut unusable_plugins = marketplace.unusable;
    unusable_plugins.retain(|entry| selected_plugin.is_none_or(|name| entry.name.as_deref() == Some(name)));

    for plugin in marketplace.plugins {
        if selected_plugin.is_some_and(|name| name != plugin.name.as_str()) {
            continue;
        }
        let include_metadata = mode.includes_metadata(plugin.policy.products.as_deref());
        let plugin = match resolve_marketplace_plugin_entry(
            path,
            (&marketplace.name, marketplace.plugin_root.as_deref()),
            plugin,
            include_metadata,
        )? {
            Ok(plugin) => plugin,
            Err(entry) => {
                // A listing for this product does not mention entries of other products.
                if include_metadata {
                    unusable_plugins.push(entry);
                }
                continue;
            }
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

    for entry in &unusable_plugins {
        warn!(
            target: "codex_core_plugins::marketplace",
            path = %path.display(),
            marketplace = %marketplace.name,
            "{entry}"
        );
    }
    confirm_marketplace_source_identity(path, root, &source_identity)?;
    Ok(Marketplace {
        name: marketplace.name,
        path: path.clone(),
        source_identity,
        interface: resolve_marketplace_interface(marketplace.interface),
        plugins,
        unusable_plugins,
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
            MarketplaceError::Io {
                context: "failed to read marketplace file",
                source: err,
            }
        }
    })?;
    serde_json::from_str(&contents).map_err(|err| MarketplaceError::InvalidMarketplaceFile {
        path: path.to_path_buf(),
        message: err.to_string(),
    })
}

fn resolve_marketplace_plugin_entry(
    marketplace_path: &AbsolutePathBuf,
    (marketplace_name, plugin_root): (&str, Option<&str>),
    plugin: RawMarketplaceManifestPlugin,
    include_metadata: bool,
) -> Result<Result<ResolvedMarketplacePlugin, UnusableMarketplacePlugin>, MarketplaceError> {
    let RawMarketplaceManifestPlugin {
        name,
        source,
        policy,
        category,
        manifest_fields,
    } = plugin;
    let unusable = |reason| UnusableMarketplacePlugin { name: Some(name.clone()), reason };
    let source = match resolve_supported_plugin_source(marketplace_path, plugin_root, source) {
        Ok(source) => source,
        Err(reason) => return Ok(Err(unusable(reason))),
    };
    let plugin_id = match PluginId::new(name.clone(), marketplace_name.to_string()) {
        Ok(plugin_id) => plugin_id,
        Err(PluginIdError::Invalid(message)) => return Ok(Err(unusable(message))),
    };
    let policy = MarketplacePluginPolicy {
        installation: policy.installation,
        authentication: policy.authentication,
        products: policy.products,
    };
    if !include_metadata {
        return Ok(Ok(ResolvedMarketplacePlugin {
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

    Ok(Ok(ResolvedMarketplacePlugin {
        plugin_id,
        source,
        policy,
        interface,
        manifest,
        manifest_fallback,
    }))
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

#[derive(Debug, Clone, Deserialize)]
#[serde(from = "RawMarketplaceManifestFile")]
struct RawMarketplaceManifest {
    name: String,
    interface: Option<RawMarketplaceManifestInterface>,
    /// The folder below the marketplace root that bare plugin names refer to.
    plugin_root: Option<String>,
    plugins: Vec<RawMarketplaceManifestPlugin>,
    unusable: Vec<UnusableMarketplacePlugin>,
}

#[derive(Deserialize)]
struct RawMarketplaceManifestFile {
    name: String,
    #[serde(default)]
    interface: Option<RawMarketplaceManifestInterface>,
    #[serde(default)]
    metadata: JsonValue,
    plugins: Vec<JsonValue>,
}

/// Each entry is decoded on its own. One that this build cannot read, for example
/// because of an unknown install policy, stays uninstallable and hides no other.
impl From<RawMarketplaceManifestFile> for RawMarketplaceManifest {
    fn from(file: RawMarketplaceManifestFile) -> Self {
        let mut plugins = Vec::with_capacity(file.plugins.len());
        let mut unusable = Vec::new();
        for entry in file.plugins {
            match RawMarketplaceManifestPlugin::deserialize(&entry) {
                Ok(plugin) => plugins.push(plugin),
                Err(err) => unusable.push(UnusableMarketplacePlugin {
                    name: entry.get("name").and_then(JsonValue::as_str).map(str::to_string),
                    reason: err.to_string(),
                }),
            }
        }
        Self {
            name: file.name,
            interface: file.interface,
            plugin_root: file
                .metadata
                .get("pluginRoot")
                .and_then(JsonValue::as_str)
                .map(str::to_string),
            plugins,
            unusable,
        }
    }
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
