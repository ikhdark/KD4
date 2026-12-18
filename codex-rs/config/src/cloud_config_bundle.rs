//! Cloud config bundle domain model and shared in-memory loader.
//!
//! The backend bundle groups cloud-delivered config and requirements fragments
//! by source bucket. `CloudConfigBundleLayers` converts those raw buckets into
//! layer entries while preserving each bucket's insertion semantics.

mod loader;

pub use self::loader::CloudConfigBundleLoadError;
pub use self::loader::CloudConfigBundleLoadErrorCode;
pub use self::loader::CloudConfigBundleLoader;
use crate::CloudConfigFragment;
use crate::ConfigLayerEntry;
use crate::RequirementSource;
use crate::RequirementsLayerEntry;
use crate::cloud_config_layers::CloudConfigLayerError;
use crate::cloud_config_layers::CloudConfigTier;
use crate::cloud_config_layers::cloud_config_layers_from_fragments_for_tier;
use crate::cloud_config_layers::cloud_config_layers_from_shared_fragments_for_tier;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde::Deserialize;
use serde::Serialize;
use std::sync::Arc;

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
