use crate::manifest::PluginManifestInterface;
use crate::manifest::load_plugin_manifest_at_path;
use crate::manifest::parse_plugin_manifest_value;
use codex_app_server_protocol::PluginAuthPolicy;
use codex_app_server_protocol::PluginInstallPolicy;
use codex_plugin::PluginId;
use codex_plugin::PluginIdError;
use codex_protocol::protocol::Product;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde::Deserialize;
use serde_json::Map as JsonMap;
use serde_json::Value as JsonValue;
use std::io;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use tracing::warn;

mod discovery;
pub(super) mod git;
mod source;

pub use discovery::ConfiguredMarketplaceRootObservation;
pub(crate) use discovery::MarketplaceDiscoveryCache;
pub(crate) use discovery::list_configured_marketplaces_with_home;
pub use discovery::list_marketplaces_with_home;
use source::RawMarketplaceManifestPluginSource;
use source::resolve_supported_plugin_source;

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
    if !interface.contains_key("websiteURL")
        && let Some(homepage) = fields.get("homepage").and_then(JsonValue::as_str)
    {
        interface.insert(
            "websiteURL".to_string(),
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
