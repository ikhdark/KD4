use super::CloudConfigBundle;
use super::CloudConfigBundleLayers;
use crate::cloud_config_layers::CloudConfigLayerError;
use crate::cloud_config_layers::cloud_config_layers_from_inputs_for_tier;
use codex_utils_absolute_path::AbsolutePathBuf;
use futures::future::BoxFuture;
use futures::future::FutureExt;
use futures::future::Shared;
use std::fmt;
use std::future::Future;
use std::sync::{Arc, OnceLock};
use thiserror::Error;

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
            fragments.config.each_ref().map(Vec::as_slice),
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
