//! Owns policy-filtered plugin catalog listings and the snapshots held during discovery.

use super::PluginMarketplaceScope;
use super::PluginsConfigInput;
use super::PluginsManager;
use crate::discoverable::ToolSuggestPluginDiscoveryInput;
use crate::is_openai_curated_marketplace_name;
use crate::manifest::load_plugin_manifest;
use crate::marketplace::ConfiguredMarketplaceRootObservation;
use crate::marketplace::MarketplaceDiscoveryCache;
use crate::marketplace::MarketplaceError;
use crate::marketplace::MarketplaceListError;
use crate::marketplace::MarketplaceListOutcome;
use crate::marketplace::MarketplaceListingMode;
use crate::marketplace::MarketplacePluginSource;
use crate::marketplace::git::is_full_git_sha;
use crate::marketplace::home_dir;
use crate::marketplace::list_configured_marketplaces_with_home;
use crate::marketplace::plugin_interface_with_marketplace_category;
use crate::marketplace_policy::MarketplacePolicy;
use crate::marketplace_policy::configured_plugins_from_stack;
use crate::startup_sync::curated_plugins_repo_path;
use crate::startup_sync::lock_curated_plugins_catalog;
use crate::startup_sync::read_curated_plugins_sha;
use crate::store::PluginStore;
use codex_plugin::PluginCapabilitySummary;
use codex_plugin::PluginId;
use codex_protocol::protocol::Product;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs::File;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use crate::manifest::PluginManifestInterface;
use crate::marketplace::MarketplaceInterface;
use crate::marketplace::MarketplacePluginManifestFallback;
use crate::marketplace::MarketplacePluginPolicy;

enum ListingPurpose<'a> {
    Catalog,
    Scoped(&'a mut HashMap<AbsolutePathBuf, String>),
    Suggestions(&'a ToolSuggestPluginDiscoveryInput),
}

impl PluginsManager {
    /// Blocking catalog listing. Async callers must use the async entry point.
    pub fn list_marketplaces_for_config(
        &self,
        config: &PluginsConfigInput,
        additional_roots: &[AbsolutePathBuf],
        include_openai_curated: bool,
    ) -> Result<ConfiguredMarketplaceListOutcome, MarketplaceError> {
        let catalog = CuratedCatalogListing::acquire(
            self.codex_home.as_path(),
            include_openai_curated,
        );
        let mut outcome = Self::list_marketplaces_with_context(
            (&self.store, self.codex_home.as_path()),
            self.restriction_product,
            config,
            additional_roots,
            catalog.as_ref(),
            ListingPurpose::Catalog,
            &mut MarketplaceDiscoveryCache::default(),
        )?;
        outcome.errors.extend(catalog.and_then(CuratedCatalogListing::into_error));
        Ok(outcome)
    }

    /// Preserve request order and first source identity while combining activation
    /// state for the same plugin advertised by more than one repository.
    /// Call on a blocking thread.
    pub fn list_marketplaces_for_scopes(
        &self,
        scopes: &[PluginMarketplaceScope],
        include_openai_curated: bool,
    ) -> Result<ConfiguredMarketplaceListOutcome, MarketplaceError> {
        // One lease for all scopes: otherwise a swap between scopes can merge
        // rows from different curated checkouts into one response.
        let catalog = CuratedCatalogListing::acquire(
            self.codex_home.as_path(),
            include_openai_curated && !scopes.is_empty(),
        );
        let mut combined = ConfiguredMarketplaceListOutcome::default();
        let mut discovery_cache = MarketplaceDiscoveryCache::for_scope_count(scopes.len());
        let mut seen = HashMap::<String, (usize, usize)>::new();
        let mut combined_sources = Vec::new();
        for scope in scopes {
            let mut scope_sources = HashMap::new();
            let outcome = Self::list_marketplaces_with_context(
                (&self.store, self.codex_home.as_path()),
                self.restriction_product,
                &scope.config,
                &scope.roots,
                catalog.as_ref(),
                ListingPurpose::Scoped(&mut scope_sources),
                &mut discovery_cache,
            )?;
            combined.errors.extend(outcome.errors);
            for mut marketplace in outcome.marketplaces {
                let marketplace_index = combined.marketplaces.len();
                let source_identity = scope_sources.remove(&marketplace.path);
                let had_plugins = !marketplace.plugins.is_empty();
                let mut plugins = Vec::new();
                for plugin in marketplace.plugins {
                    if let Some(&(marketplace_index, plugin_index)) = seen.get(&plugin.id) {
                        if !source_identity.as_ref().is_some_and(|source| {
                            combined_sources.get(marketplace_index).and_then(Option::as_ref)
                                == Some(source)
                        }) {
                            // Preserve the first declaration without attributing
                            // another source's installation to it.
                            continue;
                        }
                        let previous = &mut combined.marketplaces[marketplace_index].plugins[plugin_index];
                        if !previous.installed && plugin.installed && previous.source.is_install_materialized() {
                            previous.local_version = plugin.local_version.clone();
                        }
                        previous.installed |= plugin.installed;
                        previous.enabled |= plugin.enabled;
                        if previous.installed_version.is_none() {
                            previous.installed_version = plugin.installed_version;
                        }
                    } else {
                        seen.insert(plugin.id.clone(), (marketplace_index, plugins.len()));
                        plugins.push(plugin);
                    }
                }
                marketplace.plugins = plugins;
                if !marketplace.plugins.is_empty()
                    || (!had_plugins && !combined.marketplaces.iter()
                        .any(|previous| previous.path == marketplace.path))
                {
                    combined_sources.push(source_identity);
                    combined.marketplaces.push(marketplace);
                }
            }
        }
        combined.errors.extend(catalog.and_then(CuratedCatalogListing::into_error));
        Ok(combined)
    }

    pub async fn list_marketplaces_for_config_async(
        &self,
        config: &PluginsConfigInput,
        include_openai_curated: bool,
    ) -> Result<ConfiguredMarketplaceListOutcome, MarketplaceError> {
        self.list_marketplaces_async(config, include_openai_curated, None)
            .await
            .map(|(outcome, _)| outcome)
    }

    pub(crate) async fn list_tool_suggest_marketplaces(
        &self,
        input: &ToolSuggestPluginDiscoveryInput,
        include_openai_curated: bool,
    ) -> Result<
        (ConfiguredMarketplaceListOutcome, Option<Arc<CuratedToolSuggestSnapshot>>),
        MarketplaceError,
    > {
        self.list_marketplaces_async(&input.plugins, include_openai_curated, Some(input.clone()))
            .await
    }

    async fn list_marketplaces_async(
        &self,
        config: &PluginsConfigInput,
        include_openai_curated: bool,
        suggestions: Option<ToolSuggestPluginDiscoveryInput>,
    ) -> Result<
        (ConfiguredMarketplaceListOutcome, Option<Arc<CuratedToolSuggestSnapshot>>),
        MarketplaceError,
    > {
        let store = self.store.clone();
        let codex_home = self.codex_home.clone();
        let restriction_product = self.restriction_product;
        let config = config.clone();
        let dispatcher = tracing::dispatcher::get_default(Clone::clone);
        tokio::task::spawn_blocking(move || {
            tracing::dispatcher::with_default(&dispatcher, || {
                let catalog = CuratedCatalogListing::acquire(
                    codex_home.as_path(),
                    include_openai_curated,
                );
                let mut outcome = Self::list_marketplaces_with_context(
                    (&store, codex_home.as_path()),
                    restriction_product,
                    &config,
                    &[],
                    catalog.as_ref(),
                    match suggestions.as_ref() {
                        Some(input) => ListingPurpose::Suggestions(input),
                        None => ListingPurpose::Catalog,
                    },
                    &mut MarketplaceDiscoveryCache::default(),
                )?;
                let snapshot = if suggestions.is_some() {
                    catalog.and_then(|catalog| {
                        catalog.into_tool_suggest_snapshot(codex_home.as_path(), &mut outcome)
                    })
                } else {
                    outcome.errors.extend(catalog.and_then(CuratedCatalogListing::into_error));
                    None
                };
                Ok((outcome, snapshot))
            })
        })
        .await
        .map_err(|err| {
            MarketplaceError::InvalidPlugin(format!("failed to list plugin marketplaces: {err}"))
        })?
    }

    fn list_marketplaces_with_context(
        (store, codex_home): (&PluginStore, &Path),
        restriction_product: Option<Product>,
        config: &PluginsConfigInput,
        additional_roots: &[AbsolutePathBuf],
        catalog: Option<&CuratedCatalogListing>,
        mut purpose: ListingPurpose<'_>,
        discovery_cache: &mut MarketplaceDiscoveryCache,
    ) -> Result<ConfiguredMarketplaceListOutcome, MarketplaceError> {
        let configured_plugins = configured_plugins_from_stack(&config.config_layer_stack, codex_home);
        let effective_config = config.config_layer_stack.effective_config();
        let mode = MarketplaceListingMode::ProductFiltered(restriction_product);
        let marketplace_outcome = Self::list_marketplaces_with_policy(
            codex_home,
            config,
            additional_roots,
            catalog.and_then(CuratedCatalogListing::available_root),
            /*observations*/ None,
            mode,
            discovery_cache,
        );
        let mut seen_plugin_keys = HashSet::new();
        let marketplaces = marketplace_outcome
            .marketplaces
            .into_iter()
            .filter_map(|marketplace| {
                let marketplace_name = marketplace.name.clone();
                let source_identity = marketplace.source_identity;
                let curated = is_openai_curated_marketplace_name(&marketplace_name);
                let configured_source = effective_config.get("marketplaces")
                    .and_then(|marketplaces| marketplaces.get(&marketplace_name))
                    .filter(|_| !curated)
                    .map(|marketplace| crate::installed_marketplaces::configured_marketplace_source_identity(
                        &marketplace_name, marketplace,
                    ));
                let plugins = marketplace
                    .plugins
                    .into_iter()
                    .filter_map(|plugin| {
                        let plugin_key = format!("{}@{marketplace_name}", plugin.name);
                        // Discovery is first-source-wins, including declarations that
                        // display mode excludes before loading plugin metadata.
                        if !seen_plugin_keys.insert(plugin_key.clone())
                            || !mode.includes_metadata(plugin.policy.products.as_deref())
                        {
                            return None;
                        }
                        let configured = configured_plugins.get(&plugin_key);
                        let installation = configured
                            .and_then(|_| PluginId::new(plugin.name.clone(), marketplace_name.clone()).ok())
                            .and_then(|plugin_id| store.read_plugin(&plugin_id).ok())
                            .filter(|installation| {
                                curated || (installation.matches_marketplace_source(&source_identity)
                                    && configured_source.as_ref().is_none_or(|expected| {
                                        expected.as_ref().is_ok_and(|expected| {
                                            installation.matches_marketplace_source(expected)
                                        })
                                    }))
                            });
                        let installed_root = installation.as_ref()
                            .and_then(|installation| installation.root.as_ref());
                        let installed_version = installed_root
                            .and_then(|root| root.as_path().file_name()?.to_str())
                            .map(str::to_string);
                        let installed = installed_version.is_some();
                        // Enabled is the configured preference; only the
                        // installation and its metadata are source-bound.
                        let enabled = configured.is_some_and(|plugin| plugin.enabled);
                        let mut interface = plugin.interface;
                        let mut local_version = plugin.local_version;
                        let manifest_fallback = plugin.manifest_fallback.clone();
                        if installed
                            && plugin.source.is_install_materialized()
                            && let Some(plugin_root) = installed_root
                            && let Some(manifest) = load_plugin_manifest(plugin_root.as_path())
                        {
                            local_version = manifest.version.clone();
                            let marketplace_category = interface
                                .as_ref()
                                .and_then(|interface| interface.category.clone());
                            interface = plugin_interface_with_marketplace_category(
                                manifest.interface,
                                marketplace_category,
                            );
                        }

                        Some(ConfiguredMarketplacePlugin {
                            id: plugin_key,
                            installed_version,
                            installed,
                            enabled,
                            name: plugin.name,
                            local_version,
                            source: plugin.source,
                            policy: plugin.policy,
                            keywords: plugin.keywords,
                            interface,
                            manifest_fallback,
                        })
                    })
                    .collect::<Vec<_>>();

                if !plugins.is_empty()
                    && let ListingPurpose::Scoped(source_identities) = &mut purpose
                {
                    source_identities.insert(marketplace.path.clone(), source_identity);
                }
                (!plugins.is_empty()).then_some(ConfiguredMarketplace {
                    name: marketplace.name,
                    path: marketplace.path,
                    interface: marketplace.interface,
                    plugins,
                })
            })
            .collect();

        let mut outcome = ConfiguredMarketplaceListOutcome {
            marketplaces,
            errors: marketplace_outcome.errors,
        };
        if let ListingPurpose::Suggestions(input) = purpose {
            input.retain_local_candidates(codex_home, &effective_config, &mut outcome);
        }
        Ok(outcome)
    }

    /// Blocking discovery with the configured-root facts used by the CLI to
    /// render diagnostics and source attribution without reading the roots again.
    pub fn discover_marketplaces_for_config_with_observations(
        &self,
        config: &PluginsConfigInput,
    ) -> Result<
        (
            MarketplaceListOutcome,
            HashMap<AbsolutePathBuf, ConfiguredMarketplaceRootObservation>,
        ),
        MarketplaceError,
    > {
        let mut observations = HashMap::new();
        let catalog = CuratedCatalogListing::acquire(
            self.codex_home.as_path(),
            /*include*/ true,
        );
        let mut outcome = Self::list_marketplaces_with_policy(
            self.codex_home.as_path(),
            config,
            &[],
            catalog.as_ref().and_then(CuratedCatalogListing::available_root),
            Some(&mut observations),
            MarketplaceListingMode::Full,
            &mut MarketplaceDiscoveryCache::default(),
        );
        outcome.errors.extend(catalog.and_then(CuratedCatalogListing::into_error));
        Ok((outcome, observations))
    }

    pub(crate) async fn tool_suggest_metadata_for_marketplace_plugin(
        &self,
        marketplace_name: &str,
        plugin: &ConfiguredMarketplacePlugin,
        curated_snapshot: Option<&Arc<CuratedToolSuggestSnapshot>>,
    ) -> Result<PluginCapabilitySummary, MarketplaceError> {
        let fragment = self
            .tool_suggest_metadata_cache
            .metadata_for_plugin(
                marketplace_name,
                plugin,
                curated_snapshot,
            )
            .await?;
        Ok(fragment.project())
    }

    pub(super) fn list_marketplaces_with_policy(
        codex_home: &Path,
        config: &PluginsConfigInput,
        additional_roots: &[AbsolutePathBuf],
        curated_marketplace_path: Option<PathBuf>,
        observations: Option<&mut HashMap<AbsolutePathBuf, ConfiguredMarketplaceRootObservation>>,
        mode: MarketplaceListingMode,
        discovery_cache: &mut MarketplaceDiscoveryCache,
    ) -> MarketplaceListOutcome {
        // The curated catalog remains an additional root in the same sorted order.
        let roots = additional_roots.iter().cloned().chain(
            curated_marketplace_path.and_then(|path| AbsolutePathBuf::try_from(path).ok()),
        );
        let policy = MarketplacePolicy::from_requirements(config.config_layer_stack.requirements());
        let user_config = config.config_layer_stack.effective_config();
        let home = home_dir();
        list_configured_marketplaces_with_home(
            codex_home,
            &config.config_layer_stack,
            roots,
            home.as_deref(),
            |path, name| {
                policy
                    .validate_install_with_user_config(Some(&user_config), codex_home, path, name)
                    .is_ok()
            },
            observations,
            (mode, discovery_cache),
        )
    }
}

// This owns the catalog lease from before discovery's first file probe
// until all marketplace manifests and local bundle metadata have been read.
struct CuratedCatalogListing {
    root: PathBuf,
    lease: Result<File, String>,
}

impl CuratedCatalogListing {
    fn acquire(codex_home: &Path, include: bool) -> Option<Self> {
        if !include {
            return None;
        }
        Some(Self {
            root: curated_plugins_repo_path(codex_home),
            lease: lock_curated_plugins_catalog(codex_home),
        })
    }

    fn available_root(&self) -> Option<PathBuf> {
        self.lease.as_ref().ok()?;
        self.root.is_dir().then(|| self.root.clone())
    }

    fn into_error(self) -> Option<MarketplaceListError> {
        let message = self.lease.err()?;
        // A lock failure affects the curated catalog, not the other marketplaces.
        let path = AbsolutePathBuf::try_from(self.root).ok()?;
        Some(MarketplaceListError { path, message })
    }

    fn into_tool_suggest_snapshot(
        self,
        codex_home: &Path,
        outcome: &mut ConfiguredMarketplaceListOutcome,
    ) -> Option<Arc<CuratedToolSuggestSnapshot>> {
        if self.lease.is_err() {
            outcome.errors.extend(self.into_error());
            return None;
        }
        let lease = self.lease.ok()?;
        let checkout = curated_plugins_repo_path(codex_home);
        let canonical_checkout = std::fs::canonicalize(&checkout).ok();
        let in_checkout = |path: &Path| {
            path.starts_with(&checkout)
                || canonical_checkout.as_ref().is_some_and(|root| {
                    std::fs::canonicalize(path).is_ok_and(|path| path.starts_with(root))
                })
        };
        let mut plugin_ids = HashSet::new();
        for marketplace in &outcome.marketplaces {
            let curated_marketplace = in_checkout(marketplace.path.as_path());
            for plugin in &marketplace.plugins {
                if curated_marketplace
                    || matches!(&plugin.source, MarketplacePluginSource::Local { path }
                        if in_checkout(path.as_path()))
                {
                    plugin_ids.insert(plugin.id.clone());
                }
            }
        }
        if plugin_ids.is_empty() {
            return None;
        }
        // The export bootstrap can record the non-unique "export-backup" label.
        // Only a commit ID can safely identify content across requests.
        let revision = read_curated_plugins_sha(codex_home)
            .filter(|sha| is_full_git_sha(sha))
            .map(Arc::<str>::from);
        Some(Arc::new(CuratedToolSuggestSnapshot {
            _lease: lease,
            revision,
            plugin_ids,
        }))
    }
}

/// The checkout and its recorded revision were read under the same publication lease.
pub(crate) struct CuratedToolSuggestSnapshot {
    _lease: File,
    pub(crate) revision: Option<Arc<str>>,
    plugin_ids: HashSet<String>,
}

impl CuratedToolSuggestSnapshot {
    pub(crate) fn contains_plugin(&self, plugin_id: &str) -> bool {
        self.plugin_ids.contains(plugin_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredMarketplace {
    pub name: String,
    pub path: AbsolutePathBuf,
    pub interface: Option<MarketplaceInterface>,
    pub plugins: Vec<ConfiguredMarketplacePlugin>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredMarketplacePlugin {
    pub id: String,
    pub name: String,
    pub local_version: Option<String>,
    pub installed_version: Option<String>,
    pub source: MarketplacePluginSource,
    pub policy: MarketplacePluginPolicy,
    pub interface: Option<PluginManifestInterface>,
    pub keywords: Vec<String>,
    pub manifest_fallback: Option<MarketplacePluginManifestFallback>,
    pub installed: bool,
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfiguredMarketplaceListOutcome {
    pub marketplaces: Vec<ConfiguredMarketplace>,
    pub errors: Vec<MarketplaceListError>,
}
