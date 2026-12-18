use super::Marketplace;
use super::MarketplaceError;
use super::MarketplaceListError;
use super::MarketplaceListOutcome;
use super::MarketplaceListingMode;
use super::RawMarketplaceManifest;
use super::confirm_marketplace_source_identity;
use super::expand_marketplace;
use super::find_marketplace_manifest_path;
use super::load_marketplace;
use super::load_raw_marketplace_manifest;
use super::marketplace_root_dir;
use super::read_marketplace_source_identity;
use super::supported_marketplace_manifest_path;
use crate::installed_marketplaces::MarketplacePublicationReadBudget;
use crate::installed_marketplaces::configured_marketplace_entries;
use crate::installed_marketplaces::marketplace_install_root;
use crate::installed_marketplaces::resolve_configured_marketplace_root;
use crate::installed_marketplaces::with_marketplace_publication_read;
use codex_config::ConfigLayerStack;
use codex_git_utils::get_git_repo_root;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Component;
use std::path::Path;
use tracing::warn;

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
    (mode, discovery_cache): (MarketplaceListingMode, &mut MarketplaceDiscoveryCache),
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
            let listing_path = if home || (configured && !additional) {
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
                target: "codex_core_plugins::marketplace",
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
