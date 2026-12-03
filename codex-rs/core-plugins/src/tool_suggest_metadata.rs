use std::collections::HashMap;
use std::sync::Arc;
use std::sync::PoisonError;
use std::sync::RwLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use codex_core_skills::config_rules::SkillConfigRules;
use codex_plugin::AppDeclaration;
use codex_plugin::PluginCapabilitySummary;
use codex_plugin::PluginId;
use codex_plugin::PluginIdError;
use codex_plugin::app_connector_ids_from_declarations;
use codex_plugin::find_plugin_manifest_path;
use codex_plugin::prompt_safe_plugin_description;
use codex_protocol::auth::AuthMode;
use codex_protocol::protocol::Product;
use codex_utils_absolute_path::AbsolutePathBuf;
use tokio::sync::Semaphore;
use tokio::sync::watch;

use crate::app_mcp_routing::apply_app_mcp_routing_policy;
use crate::loader::PluginSkillInventory;
use crate::loader::load_plugin_apps_from_manifest;
use crate::loader::load_plugin_mcp_servers_from_manifest;
use crate::loader::load_plugin_skill_inventory;
use crate::manager::ConfiguredMarketplacePlugin;
use crate::manager::CuratedToolSuggestSnapshot;
use crate::manager::remote_plugin_install_required_description;
use crate::manifest::PluginManifest;
use crate::manifest::parse_plugin_manifest;
use crate::marketplace::MarketplaceError;
use crate::marketplace::MarketplacePluginSource;

const MAX_TOOL_SUGGEST_METADATA_CACHE_ENTRIES: usize = 1024;
const MAX_NON_CURATED_METADATA_LOADS: usize = 4;

type ToolSuggestMetadataEntry = Result<Arc<ToolSuggestMetadataFragment>, ToolSuggestMetadataError>;

#[derive(Clone)]
enum ToolSuggestMetadataError {
    InvalidIdentity(String),
    InvalidManifest,
    Unavailable(String),
}

impl From<ToolSuggestMetadataError> for MarketplaceError {
    fn from(err: ToolSuggestMetadataError) -> Self {
        Self::InvalidPlugin(match err {
            ToolSuggestMetadataError::InvalidIdentity(message)
            | ToolSuggestMetadataError::Unavailable(message) => message,
            ToolSuggestMetadataError::InvalidManifest => "missing or invalid plugin.json".to_string(),
        })
    }
}

/// Source-derived plugin metadata cached for tool suggestions.
///
/// `PluginsManager` clears these entries alongside its loaded-plugin cache. Current skill config
/// and auth routing are projected after each lookup and are not part of this cache.
/// Each manager owns one cache and supplies its immutable restriction product on every load.
pub(crate) struct ToolSuggestMetadataCache {
    state: Arc<RwLock<ToolSuggestMetadataCacheState>>,
    non_curated_load_semaphore: Arc<Semaphore>,
}

#[derive(Default)]
struct ToolSuggestMetadataCacheState {
    generation: u64,
    entries: HashMap<PluginArtifactIdentity, RetainedMetadata>,
    access_clock: AtomicU64,
    loading: HashMap<PluginArtifactIdentity, ToolSuggestMetadataInFlight>,
}

struct RetainedMetadata {
    value: ToolSuggestMetadataEntry,
    last_access: AtomicU64,
}

impl ToolSuggestMetadataCacheState {
    fn get(&self, artifact: &PluginArtifactIdentity) -> Option<ToolSuggestMetadataEntry> {
        let entry = self.entries.get(artifact)?;
        let access = self.access_clock.fetch_add(1, Ordering::Relaxed);
        // Concurrent readers may finish out of order; never move a hit backwards.
        entry.last_access.fetch_max(access, Ordering::Relaxed);
        Some(entry.value.clone())
    }

    fn retain(&mut self, artifact: &PluginArtifactIdentity, entry: &ToolSuggestMetadataEntry) {
        if !artifact.should_retain(entry) || self.entries.contains_key(artifact) {
            return;
        }
        if self.entries.len() >= MAX_TOOL_SUGGEST_METADATA_CACHE_ENTRIES {
            // Capacity is fixed; scan only on admission, not on retained hits.
            let oldest = self.entries.iter()
                .min_by_key(|(_, entry)| entry.last_access.load(Ordering::Relaxed))
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(artifact.clone(), RetainedMetadata {
            value: entry.clone(),
            last_access: AtomicU64::new(self.access_clock.fetch_add(1, Ordering::Relaxed)),
        });
    }
}

struct ToolSuggestMetadataInFlight {
    receiver: watch::Receiver<Option<ToolSuggestMetadataEntry>>,
    current: Arc<AtomicBool>,
}

struct ToolSuggestMetadataLoad {
    state: Arc<RwLock<ToolSuggestMetadataCacheState>>,
    generation: u64,
    artifact: PluginArtifactIdentity,
    sender: Option<watch::Sender<Option<ToolSuggestMetadataEntry>>>,
    current: Arc<AtomicBool>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct PluginArtifactIdentity {
    plugin_id: String,
    source: MarketplacePluginSource,
    local_version: Option<String>,
    scope: PluginArtifactScope,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum PluginArtifactScope {
    NonCurated,
    Curated { revision: Option<Arc<str>> },
}

impl PluginArtifactIdentity {
    fn should_retain(&self, entry: &ToolSuggestMetadataEntry) -> bool {
        match (&self.scope, entry) {
            // A legacy curated checkout has no identity that can survive publication. Sharing an
            // active read is safe only while the task and its joiners hold the publication lease.
            (PluginArtifactScope::Curated { revision: None }, _)
            | (_, Err(ToolSuggestMetadataError::Unavailable(_))) => false,
            // A mutable local manifest can be corrected without changing the artifact key.
            (PluginArtifactScope::NonCurated, Err(ToolSuggestMetadataError::InvalidManifest)) => false,
            _ => true,
        }
    }
}

pub(crate) struct ToolSuggestMetadataFragment {
    config_name: String,
    display_name: String,
    description: Option<String>,
    mcp_servers: HashMap<String, ()>,
    app_declarations: Vec<AppDeclaration>,
    skill_inventory: Option<PluginSkillInventory>,
}

impl ToolSuggestMetadataFragment {
    pub(crate) fn project(
        &self,
        skill_config_rules: &SkillConfigRules,
        auth_mode: Option<AuthMode>,
    ) -> PluginCapabilitySummary {
        let mut app_declarations = self.app_declarations.clone();
        let mut mcp_servers = self.mcp_servers.clone();
        if auth_mode.is_some() {
            apply_app_mcp_routing_policy(
                &mut app_declarations,
                &mut mcp_servers,
                auth_mode,
                /*plugin_active*/ true,
            );
        }
        let mut mcp_server_names = mcp_servers.into_keys().collect::<Vec<_>>();
        mcp_server_names.sort_unstable();

        PluginCapabilitySummary {
            config_name: self.config_name.clone(),
            display_name: self.display_name.clone(),
            description: self.description.clone(),
            has_skills: self
                .skill_inventory
                .as_ref()
                .is_some_and(|inventory| inventory.has_enabled_skills(skill_config_rules)),
            mcp_server_names,
            app_connector_ids: app_connector_ids_from_declarations(&app_declarations),
        }
    }
}

impl ToolSuggestMetadataCache {
    pub(crate) fn new() -> Self {
        Self {
            state: Arc::default(),
            non_curated_load_semaphore: Arc::new(Semaphore::new(MAX_NON_CURATED_METADATA_LOADS)),
        }
    }

    pub(crate) fn clear(&self) {
        let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
        state.generation = state.generation.wrapping_add(1);
        state.entries.clear();
        state.loading.clear();
    }

    pub(crate) fn invalidate_local_publication(&self, plugin_key: &str, root: &std::path::Path) {
        let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
        let affected = |artifact: &PluginArtifactIdentity| {
            matches!(&artifact.source, MarketplacePluginSource::Local { path }
                if artifact.plugin_id == plugin_key || path.as_path().starts_with(root))
        };
        state.entries.retain(|artifact, _| !affected(artifact));
        state.loading.retain(|artifact, in_flight| {
            if affected(artifact) {
                in_flight.current.store(false, Ordering::Release);
                false
            } else {
                true
            }
        });
    }

    pub(crate) async fn metadata_for_plugin(
        &self,
        marketplace_name: &str,
        plugin: &ConfiguredMarketplacePlugin,
        restriction_product: Option<Product>,
        curated_snapshot: Option<&Arc<CuratedToolSuggestSnapshot>>,
    ) -> Result<Arc<ToolSuggestMetadataFragment>, MarketplaceError> {
        let artifact = PluginArtifactIdentity {
            plugin_id: plugin.id.clone(),
            source: plugin.source.clone(),
            local_version: plugin.local_version.clone(),
            scope: match curated_snapshot {
                Some(snapshot) => PluginArtifactScope::Curated {
                    revision: snapshot.revision.clone(),
                },
                None => PluginArtifactScope::NonCurated,
            },
        };

        loop {
            let generation = {
                let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
                if let Some(entry) = state.get(&artifact) {
                    return entry.map_err(MarketplaceError::from);
                }
                state.generation
            };

            let MarketplacePluginSource::Local { path: plugin_root } = &plugin.source else {
                // Git/npm suggestions project only the advertised source. They never enter the
                // in-flight registry or wait for a filesystem load.
                let entry = source_only_metadata(marketplace_name, plugin);
                let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
                if state.generation == generation {
                    state.retain(&artifact, &entry);
                } else if curated_snapshot.is_none() {
                    continue;
                }
                return entry.map_err(MarketplaceError::from);
            };

            let (generation, mut receiver, current, load) = {
                let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
                if let Some(entry) = state.get(&artifact) {
                    return entry.map_err(MarketplaceError::from);
                }
                let generation = state.generation;
                if let Some(in_flight) = state.loading.get(&artifact) {
                    (generation, in_flight.receiver.clone(), Arc::clone(&in_flight.current), None)
                } else {
                    let (sender, receiver) = watch::channel(None);
                    let current = Arc::new(AtomicBool::new(true));
                    state.loading.insert(artifact.clone(), ToolSuggestMetadataInFlight {
                        receiver: receiver.clone(),
                        current: Arc::clone(&current),
                    });
                    let load = ToolSuggestMetadataLoad {
                        state: Arc::clone(&self.state),
                        generation,
                        artifact: artifact.clone(),
                        sender: Some(sender),
                        current: Arc::clone(&current),
                    };
                    (generation, receiver, current, Some(load))
                }
            };

            if let Some(load) = load {
                let marketplace_name = marketplace_name.to_string();
                let plugin = plugin.clone();
                let plugin_root = plugin_root.clone();
                let curated_snapshot = curated_snapshot.cloned();
                let semaphore = Arc::clone(&self.non_curated_load_semaphore);
                // The task owns the read, its lease, and publication even when the first
                // caller is cancelled. Never wait on unrelated local work under a curated lease.
                tokio::spawn(async move {
                    let _load_permit = if curated_snapshot.is_some() {
                        None
                    } else {
                        match semaphore.acquire().await {
                            Ok(permit) => Some(permit),
                            Err(_) => {
                                load.publish(
                                    Err(ToolSuggestMetadataError::Unavailable(
                                        "tool-suggest metadata cache loader closed".to_string(),
                                    )),
                                    /*curated_snapshot*/ None,
                                );
                                return;
                            }
                        }
                    };
                    if curated_snapshot.is_none() && !load.is_current() {
                        return;
                    }

                    let entry = load_local_plugin_metadata(
                        &marketplace_name,
                        &plugin,
                        &plugin_root,
                        restriction_product,
                    )
                    .await;
                    load.publish(entry, curated_snapshot);
                });
            }

            let entry = receiver
                .wait_for(Option::is_some)
                .await
                .ok()
                .and_then(|entry| (*entry).clone());
            if curated_snapshot.is_none()
                && (!current.load(Ordering::Acquire)
                    || self.state.read().unwrap_or_else(PoisonError::into_inner).generation != generation)
            {
                continue;
            }
            return entry
                .ok_or_else(|| {
                    let kind = if curated_snapshot.is_some() { "curated" } else { "local" };
                    MarketplaceError::InvalidPlugin(format!(
                        "failed to load {kind} plugin metadata: metadata task closed"
                    ))
                })?
                .map_err(MarketplaceError::from);
        }
    }
}

impl ToolSuggestMetadataLoad {
    fn is_current(&self) -> bool {
        self.current.load(Ordering::Acquire)
            && self.state.read().unwrap_or_else(PoisonError::into_inner).generation == self.generation
    }

    fn publish(
        mut self,
        entry: ToolSuggestMetadataEntry,
        curated_snapshot: Option<Arc<CuratedToolSuggestSnapshot>>,
    ) {
        {
            let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
            if state.generation == self.generation && self.current.load(Ordering::Acquire) {
                state.retain(&self.artifact, &entry);
                state.loading.remove(&self.artifact);
            }
        }
        // The task must release its lease before callers can advance to the next phase.
        drop(curated_snapshot);
        if let Some(sender) = self.sender.take() {
            sender.send_replace(Some(entry));
        }
    }
}

impl Drop for ToolSuggestMetadataLoad {
    fn drop(&mut self) {
        if self.sender.is_some() {
            // Retire an abandoned task without touching a replacement from a newer generation.
            let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
            if state.generation == self.generation && self.current.load(Ordering::Acquire) {
                state.loading.remove(&self.artifact);
            }
        }
    }
}

fn source_only_metadata(
    marketplace_name: &str,
    plugin: &ConfiguredMarketplacePlugin,
) -> ToolSuggestMetadataEntry {
    let _ = validated_plugin_id(marketplace_name, plugin)?;
    Ok(Arc::new(ToolSuggestMetadataFragment {
        config_name: plugin.id.clone(),
        display_name: plugin.name.clone(),
        description: prompt_safe_plugin_description(Some(
            &remote_plugin_install_required_description(&plugin.source),
        )),
        mcp_servers: HashMap::new(),
        app_declarations: Vec::new(),
        skill_inventory: None,
    }))
}

fn validated_plugin_id(
    marketplace_name: &str,
    plugin: &ConfiguredMarketplacePlugin,
) -> Result<PluginId, ToolSuggestMetadataError> {
    PluginId::new(plugin.name.clone(), marketplace_name.to_string()).map_err(|err| match err {
        PluginIdError::Invalid(message) => ToolSuggestMetadataError::InvalidIdentity(message),
    })
}

fn read_local_manifest(
    plugin_root: &AbsolutePathBuf,
) -> Result<PluginManifest, ToolSuggestMetadataError> {
    if !plugin_root.as_path().is_dir() {
        return Err(ToolSuggestMetadataError::Unavailable(
            "path does not exist or is not a directory".to_string(),
        ));
    }

    let unavailable_manifest = || {
        ToolSuggestMetadataError::Unavailable("missing or invalid plugin.json".to_string())
    };
    let manifest_path =
        find_plugin_manifest_path(plugin_root.as_path()).ok_or_else(unavailable_manifest)?;
    let contents = crate::manifest::read_manifest_text(&manifest_path).map_err(|err| {
        tracing::warn!(path = %manifest_path.display(), "failed to read plugin manifest: {err}");
        unavailable_manifest()
    })?;
    parse_plugin_manifest(plugin_root.as_path(), &manifest_path, &contents).map_err(|err| {
        tracing::warn!(path = %manifest_path.display(), "failed to parse plugin manifest: {err}");
        if err.is_syntax() || err.is_data() {
            ToolSuggestMetadataError::InvalidManifest
        } else {
            unavailable_manifest()
        }
    })
}

async fn load_local_plugin_metadata(
    marketplace_name: &str,
    plugin: &ConfiguredMarketplacePlugin,
    plugin_root: &AbsolutePathBuf,
    restriction_product: Option<Product>,
) -> ToolSuggestMetadataEntry {
    let plugin_id = validated_plugin_id(marketplace_name, plugin)?;
    let root_for_manifest = plugin_root.clone();
    let manifest = tokio::task::spawn_blocking(move || read_local_manifest(&root_for_manifest))
        .await
        .map_err(|err| {
            ToolSuggestMetadataError::Unavailable(format!("failed to read plugin manifest: {err}"))
        })??;
    // Auth routing is projected per lookup, so load the declared capabilities from the
    // manifest already parsed above.
    let (skill_inventory, mcp_servers, app_declarations) = tokio::join!(
        load_plugin_skill_inventory(
            plugin_root,
            &plugin_id,
            &manifest,
            restriction_product,
            /*plugin_skill_snapshots*/ None,
        ),
        load_plugin_mcp_servers_from_manifest(
            plugin_root.as_path(),
            &manifest.paths,
            /*plugin_policy*/ None,
        ),
        load_plugin_apps_from_manifest(plugin_root.as_path(), &manifest.paths)
    );
    let mcp_servers = mcp_servers.into_keys().map(|name| (name, ())).collect();

    Ok(Arc::new(ToolSuggestMetadataFragment {
        config_name: plugin.id.clone(),
        display_name: plugin.name.clone(),
        description: prompt_safe_plugin_description(manifest.description.as_deref()),
        mcp_servers,
        app_declarations,
        skill_inventory: Some(skill_inventory),
    }))
}
