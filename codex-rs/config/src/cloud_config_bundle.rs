//! Cloud config bundle domain model and shared in-memory loader.
//!
//! The backend bundle groups cloud-delivered config and requirements fragments
//! by source bucket. `CloudConfigBundleLayers` converts those raw buckets into
//! layer entries while preserving each bucket's insertion semantics.

use crate::CloudConfigFragment;
use crate::ConfigLayerEntry;
use crate::RequirementSource;
use crate::RequirementsLayerEntry;
use crate::cloud_config_layers::CloudConfigLayerError;
use crate::cloud_config_layers::CloudConfigTier;
use crate::cloud_config_layers::cloud_config_layers_from_fragments_for_tier;
use crate::cloud_config_layers::cloud_config_layers_from_inputs_for_tier;
use crate::cloud_config_layers::cloud_config_layers_from_shared_fragments_for_tier;
use codex_utils_absolute_path::AbsolutePathBuf;
use futures::future::BoxFuture;
use futures::future::FutureExt;
use futures::future::Shared;
use serde::Deserialize;
use serde::Serialize;
use std::fmt;
use std::future::Future;
use std::sync::{Arc, OnceLock};
use thiserror::Error;

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct CloudConfigBundle {
    pub config_toml: CloudConfigTomlBundle,
    pub requirements_toml: CloudRequirementsTomlBundle,
}

impl CloudConfigBundle {
    pub fn is_empty(&self) -> bool {
        let CloudConfigTomlBundle {
            baseline: config_baseline,
            enterprise_managed: config_enterprise_managed,
            system_overlay: config_system_overlay,
        } = &self.config_toml;
        let CloudRequirementsTomlBundle {
            baseline: requirements_baseline,
            enterprise_managed: requirements_enterprise_managed,
            system_overlay: requirements_system_overlay,
        } = &self.requirements_toml;

        config_baseline.is_empty()
            && config_enterprise_managed.is_empty()
            && config_system_overlay.is_empty()
            && requirements_baseline.is_empty()
            && requirements_enterprise_managed.is_empty()
            && requirements_system_overlay.is_empty()
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct CloudConfigTomlBundle {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub baseline: Vec<CloudConfigFragment>,
    pub enterprise_managed: Vec<CloudConfigFragment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub system_overlay: Vec<CloudConfigFragment>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct CloudRequirementsTomlBundle {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub baseline: Vec<CloudRequirementsFragment>,
    pub enterprise_managed: Vec<CloudRequirementsFragment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub system_overlay: Vec<CloudRequirementsFragment>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CloudRequirementsFragment {
    pub id: String,
    pub name: String,
    pub contents: String,
}

/// Cloud config bundle converted into semantic layer buckets.
///
/// This is not a final config stack. Callers still decide where each bucket is
/// inserted relative to local/system/user layers.
///
/// Each bucket is in ascending precedence order within its own tier.
#[derive(Clone, Debug, Default)]
pub struct CloudConfigBundleLayers {
    pub baseline_config: Vec<ConfigLayerEntry>,
    pub enterprise_managed_config: Vec<ConfigLayerEntry>,
    pub system_overlay_config: Vec<ConfigLayerEntry>,
    pub baseline_requirements: Vec<RequirementsLayerEntry>,
    pub enterprise_managed_requirements: Vec<RequirementsLayerEntry>,
    pub system_overlay_requirements: Vec<RequirementsLayerEntry>,
}

impl CloudConfigBundleLayers {
    pub fn from_bundle(
        bundle: CloudConfigBundle,
        base_dir: &AbsolutePathBuf,
    ) -> Result<Self, CloudConfigLayerError> {
        Self::from_bundle_impl(bundle, base_dir, /*strict_config*/ false)
    }

    pub fn from_bundle_strict_config(
        bundle: CloudConfigBundle,
        base_dir: &AbsolutePathBuf,
    ) -> Result<Self, CloudConfigLayerError> {
        Self::from_bundle_impl(bundle, base_dir, /*strict_config*/ true)
    }

    /// Build candidate layers with the same non-strict semantics as `from_bundle`,
    /// without taking or cloning the raw configuration bundle.
    pub fn from_borrowed_bundle(
        bundle: &CloudConfigBundle,
        base_dir: &AbsolutePathBuf,
    ) -> Result<Self, CloudConfigLayerError> {
        Self::from_shared_bundle(bundle, base_dir, /*strict_config*/ false)
    }

    pub(crate) fn from_shared_bundle(
        bundle: &CloudConfigBundle,
        base_dir: &AbsolutePathBuf,
        strict_config: bool,
    ) -> Result<Self, CloudConfigLayerError> {
        let CloudConfigBundle {
            config_toml:
                CloudConfigTomlBundle {
                    baseline,
                    enterprise_managed,
                    system_overlay,
                },
            requirements_toml: CloudRequirementsTomlBundle {
                baseline: requirements_baseline,
                enterprise_managed: requirements_enterprise_managed,
                system_overlay: requirements_system_overlay,
            },
        } = bundle;

        Self::from_buckets(
            [
                baseline.as_slice(),
                enterprise_managed.as_slice(),
                system_overlay.as_slice(),
            ],
            [
                requirements_baseline.iter().map(borrow_requirements_fragment),
                requirements_enterprise_managed.iter().map(borrow_requirements_fragment),
                requirements_system_overlay.iter().map(borrow_requirements_fragment),
            ],
            base_dir,
            |fragments, tier| {
                cloud_config_layers_from_shared_fragments_for_tier(
                    fragments,
                    base_dir,
                    tier,
                    strict_config,
                )
            },
        )
    }

    fn from_bundle_impl(
        bundle: CloudConfigBundle,
        base_dir: &AbsolutePathBuf,
        strict_config: bool,
    ) -> Result<Self, CloudConfigLayerError> {
        // Keep these destructurings exhaustive so new buckets have explicit placement.
        let CloudConfigBundle {
            config_toml:
                CloudConfigTomlBundle {
                    baseline: config_baseline,
                    enterprise_managed: config_enterprise_managed,
                    system_overlay: config_system_overlay,
                },
            requirements_toml:
                CloudRequirementsTomlBundle {
                    baseline: requirements_baseline,
                    enterprise_managed: requirements_enterprise_managed,
                    system_overlay: requirements_system_overlay,
                },
        } = bundle;

        Self::from_buckets(
            [
                config_baseline,
                config_enterprise_managed,
                config_system_overlay,
            ],
            [
                requirements_baseline.into_iter().map(own_requirements_fragment),
                requirements_enterprise_managed.into_iter().map(own_requirements_fragment),
                requirements_system_overlay.into_iter().map(own_requirements_fragment),
            ],
            base_dir,
            |fragments, tier| {
                cloud_config_layers_from_fragments_for_tier(fragments, base_dir, tier, strict_config)
            },
        )
    }

    fn from_buckets<C, R: Into<Arc<str>>>(
        [config_baseline, config_enterprise_managed, config_system_overlay]: [C; 3],
        [requirements_baseline, requirements_enterprise_managed, requirements_system_overlay]:
            [impl DoubleEndedIterator<Item = (String, String, R)>; 3],
        base_dir: &AbsolutePathBuf,
        config_layers: impl Fn(C, CloudConfigTier) -> Result<Vec<ConfigLayerEntry>, CloudConfigLayerError>,
    ) -> Result<Self, CloudConfigLayerError> {
        Ok(Self {
            baseline_config: config_layers(config_baseline, CloudConfigTier::Baseline)?,
            enterprise_managed_config: config_layers(
                config_enterprise_managed,
                CloudConfigTier::EnterpriseManaged,
            )?,
            system_overlay_config: config_layers(
                config_system_overlay,
                CloudConfigTier::SystemOverlay,
            )?,
            baseline_requirements: requirements_layers_from_fragments(
                requirements_baseline,
                base_dir,
                CloudConfigTier::Baseline,
            ),
            enterprise_managed_requirements: requirements_layers_from_fragments(
                requirements_enterprise_managed,
                base_dir,
                CloudConfigTier::EnterpriseManaged,
            ),
            system_overlay_requirements: requirements_layers_from_fragments(
                requirements_system_overlay,
                base_dir,
                CloudConfigTier::SystemOverlay,
            ),
        })
    }
}

fn borrow_requirements_fragment(fragment: &CloudRequirementsFragment) -> (String, String, &str) {
    (fragment.id.clone(), fragment.name.clone(), fragment.contents.as_str())
}

fn own_requirements_fragment(fragment: CloudRequirementsFragment) -> (String, String, String) {
    (fragment.id, fragment.name, fragment.contents)
}

fn requirements_layers_from_fragments<R: Into<Arc<str>>>(
    fragments: impl DoubleEndedIterator<Item = (String, String, R)>,
    base_dir: &AbsolutePathBuf,
    tier: CloudConfigTier,
) -> Vec<RequirementsLayerEntry> {
    // Bundle fragments arrive highest-priority first; composition folds low to high.
    fragments
        .rev()
        .map(|(id, name, contents)| {
            let source = match tier {
                CloudConfigTier::Baseline => RequirementSource::CloudBaseline { id, name },
                CloudConfigTier::EnterpriseManaged => {
                    RequirementSource::EnterpriseManaged { id, name }
                }
                CloudConfigTier::SystemOverlay => RequirementSource::CloudSystemOverlay { id, name },
            };
            RequirementsLayerEntry::from_shared_toml(source, contents.into())
                .with_base_dir(base_dir.clone())
        })
        .collect()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CloudConfigBundleLoadErrorCode {
    Auth,
    Timeout,
    RequestFailed,
    InvalidBundle,
    Internal,
}

#[derive(Clone, Debug, Eq, Error, PartialEq)]
#[error("{message}")]
pub struct CloudConfigBundleLoadError {
    code: CloudConfigBundleLoadErrorCode,
    message: String,
    status_code: Option<u16>,
}

impl CloudConfigBundleLoadError {
    pub fn new(
        code: CloudConfigBundleLoadErrorCode,
        status_code: Option<u16>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            status_code,
        }
    }

    pub fn code(&self) -> CloudConfigBundleLoadErrorCode {
        self.code
    }

    pub fn status_code(&self) -> Option<u16> {
        self.status_code
    }
}

#[derive(Clone)]
pub struct CloudConfigBundleLoader {
    state: std::sync::Arc<std::sync::Mutex<BundleLoadState>>,
    retry_factory: Option<std::sync::Arc<dyn Fn() -> BundleLoadFuture + Send + Sync>>,
    publication_guard: Option<std::sync::Arc<BundlePublicationGuard>>,
    loaded_generation: Option<std::sync::Arc<std::sync::Mutex<Option<u64>>>>,
}

type BundlePublicationGuard =
    dyn Fn(&mut dyn FnMut()) -> Result<(), CloudConfigBundleLoadError> + Send + Sync;

type BundleLoadFuture =
    Shared<BoxFuture<'static, Result<Option<Arc<CloudBundleSnapshot>>, CloudConfigBundleLoadError>>>;

type SharedFragment = (String, String, Arc<str>);

#[derive(Default)]
struct SharedBundleFragments {
    config: [Vec<SharedFragment>; 3],
    requirements: [Vec<SharedFragment>; 3],
}

struct CloudBundleSnapshot {
    bundle: Arc<CloudConfigBundle>,
    fragments: OnceLock<SharedBundleFragments>,
}

impl CloudBundleSnapshot {
    fn new(bundle: CloudConfigBundle) -> Self {
        Self {
            bundle: Arc::new(bundle),
            fragments: OnceLock::new(),
        }
    }

    fn layers(
        &self,
        base_dir: &AbsolutePathBuf,
        strict_config: bool,
    ) -> Result<CloudConfigBundleLayers, CloudConfigLayerError> {
        let fragments = self.fragments.get_or_init(|| {
            let config = &self.bundle.config_toml;
            let requirements = &self.bundle.requirements_toml;
            SharedBundleFragments {
                config: [&config.baseline, &config.enterprise_managed, &config.system_overlay]
                    .map(|bucket| bucket.iter().map(|fragment| {
                        (fragment.id.clone(), fragment.name.clone(), Arc::from(fragment.contents.as_str()))
                    }).collect()),
                requirements: [
                    &requirements.baseline,
                    &requirements.enterprise_managed,
                    &requirements.system_overlay,
                ].map(|bucket| bucket.iter().map(|fragment| {
                    (fragment.id.clone(), fragment.name.clone(), Arc::from(fragment.contents.as_str()))
                }).collect()),
            }
        });
        CloudConfigBundleLayers::from_buckets(
            fragments.config.each_ref().map(|bucket| bucket.as_slice()),
            fragments.requirements.each_ref().map(|bucket| bucket.iter().cloned()),
            base_dir,
            |bucket, tier| cloud_config_layers_from_inputs_for_tier(
                bucket.iter().cloned(), base_dir, tier, strict_config,
            ),
        )
    }
}

fn shared_bundle_future<F>(future: F) -> BundleLoadFuture
where
    F: Future<Output = Result<Option<CloudConfigBundle>, CloudConfigBundleLoadError>>
        + Send
        + 'static,
{
    future
        .map(|result| result.map(|bundle| bundle.map(|bundle| Arc::new(CloudBundleSnapshot::new(bundle)))))
        .boxed()
        .shared()
}

struct BundleLoadState {
    generation: u64,
    future: Option<BundleLoadFuture>,
}

impl CloudConfigBundleLoader {
    pub fn new<F>(fut: F) -> Self
    where
        F: Future<Output = Result<Option<CloudConfigBundle>, CloudConfigBundleLoadError>>
            + Send
            + 'static,
    {
        Self {
            state: std::sync::Arc::new(std::sync::Mutex::new(BundleLoadState {
                generation: 0,
                future: Some(shared_bundle_future(fut)),
            })),
            retry_factory: None,
            publication_guard: None,
            loaded_generation: None,
        }
    }

    /// Share each bounded fetch attempt and retain successful snapshots. After a
    /// transient failure, a later caller may start another attempt; this method
    /// adds no retries inside a configuration load or changes to service budgets.
    pub fn retryable<F, Fut>(factory: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<CloudConfigBundle>, CloudConfigBundleLoadError>>
            + Send
            + 'static,
    {
        let factory: std::sync::Arc<dyn Fn() -> BundleLoadFuture + Send + Sync> =
            std::sync::Arc::new(move || shared_bundle_future(factory()));
        Self {
            state: std::sync::Arc::new(std::sync::Mutex::new(BundleLoadState {
                generation: 0,
                future: Some(factory()),
            })),
            retry_factory: Some(factory),
            publication_guard: None,
            loaded_generation: None,
        }
    }

    /// The guard must call the publication exactly once while its identity is current.
    pub fn with_publication_guard(
        mut self,
        guard: impl Fn(&mut dyn FnMut()) -> Result<(), CloudConfigBundleLoadError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.publication_guard = Some(std::sync::Arc::new(guard));
        self
    }

    pub fn validate_current(&self) -> Result<(), CloudConfigBundleLoadError> {
        self.publish_if_current(|| ())
    }

    /// Synchronous only: never perform I/O or re-enter the authority in `publish`.
    pub fn publish_if_current<T>(
        &self,
        publish: impl FnOnce() -> T,
    ) -> Result<T, CloudConfigBundleLoadError> {
        match &self.publication_guard {
            Some(guard) => {
                let mut publish = Some(publish);
                let mut result = None;
                guard(&mut || {
                    if let Some(publish) = publish.take() {
                        result = Some(publish());
                    }
                })?;
                result.ok_or_else(|| {
                    CloudConfigBundleLoadError::new(
                        CloudConfigBundleLoadErrorCode::Internal,
                        None,
                        "policy guard did not publish",
                    )
                })
            }
            None => Ok(publish()),
        }
    }

    /// Creates a scope for one effective-config load. Clones of this scope record
    /// the generation acquired by `get`, not whichever attempt is current later.
    pub fn for_load(&self) -> Self {
        let mut loader = self.clone();
        loader.loaded_generation = Some(std::sync::Arc::new(std::sync::Mutex::new(None)));
        loader
    }

    /// Rejects only the candidate acquired by this load scope, if it acquired one.
    pub fn reject_loaded_candidate(&self) {
        let generation = self.loaded_generation.as_ref().and_then(|generation| {
            *generation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        if let Some(generation) = generation {
            self.reject_candidate(generation);
        }
    }

    /// A download is only a candidate until the complete effective config validates.
    /// Do not discard a newer attempt, an in-flight attempt, or a terminal request error.
    fn reject_candidate(&self, generation: u64) {
        if self.retry_factory.is_none() {
            return;
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.generation == generation
            && state
                .future
                .as_ref()
                .and_then(|future| future.peek())
                .is_some_and(Result::is_ok)
        {
            state.generation += 1;
            state.future = None;
        }
    }

    /// Fetch an owned copy for callers that need to mutate the bundle.
    pub async fn get(&self) -> Result<Option<CloudConfigBundle>, CloudConfigBundleLoadError> {
        self.get_shared()
            .await
            .map(|bundle| bundle.as_deref().cloned())
    }

    /// Read the immutable cached candidate without copying its payload.
    pub async fn get_shared(
        &self,
    ) -> Result<Option<Arc<CloudConfigBundle>>, CloudConfigBundleLoadError> {
        self.get_snapshot()
            .await
            .map(|snapshot| snapshot.map(|snapshot| Arc::clone(&snapshot.bundle)))
    }

    pub(crate) async fn load_layers(
        &self,
        base_dir: &std::path::Path,
        strict_config: bool,
    ) -> std::io::Result<Option<CloudConfigBundleLayers>> {
        self.get_snapshot()
            .await
            .map_err(std::io::Error::other)?
            .map(|snapshot| {
                let base_dir = AbsolutePathBuf::from_absolute_path(base_dir)?;
                snapshot.layers(&base_dir, strict_config).map_err(std::io::Error::from)
            })
            .transpose()
    }

    async fn get_snapshot(
        &self,
    ) -> Result<Option<Arc<CloudBundleSnapshot>>, CloudConfigBundleLoadError> {
        self.validate_current()?;
        let (generation, future) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Only retryable loaders clear a failed attempt, so an empty slot has a factory.
            let future = match (&state.future, &self.retry_factory) {
                (Some(future), _) => future.clone(),
                (None, Some(retry_factory)) => state.future.insert(retry_factory()).clone(),
                (None, None) => {
                    return Err(CloudConfigBundleLoadError::new(
                        CloudConfigBundleLoadErrorCode::Internal,
                        /*status_code*/ None,
                        "cloud config bundle loader has no pending load attempt",
                    ));
                }
            };
            (state.generation, future)
        };
        let result = future.await;
        self.validate_current()?;
        let retryable = result
            .as_ref()
            .err()
            .is_some_and(|error| match error.code() {
                CloudConfigBundleLoadErrorCode::Timeout => true,
                CloudConfigBundleLoadErrorCode::RequestFailed => {
                    error.status_code().is_none_or(|status| {
                        status == 408 || status == 429 || (500..600).contains(&status)
                    })
                }
                _ => false,
            });
        if retryable && self.retry_factory.is_some() {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.generation == generation {
                state.generation += 1;
                state.future = None;
            }
        }
        self.publish_if_current(|| {
            if result.is_ok()
                && let Some(loaded_generation) = &self.loaded_generation
            {
                *loaded_generation
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(generation);
            }
            result
        })?
    }
}

impl fmt::Debug for CloudConfigBundleLoader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CloudConfigBundleLoader").finish()
    }
}

impl Default for CloudConfigBundleLoader {
    fn default() -> Self {
        Self::new(async { Ok(None) })
    }
}
