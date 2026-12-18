//! Catalog validation, quarantine and selection shared by discovery and cache loading.

use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CoreResult;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelPreset;

pub(crate) fn build_available_models(models: &[ModelInfo]) -> Vec<ModelPreset> {
    let mut models: Vec<_> = models.iter().collect();
    models.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.slug.cmp(&b.slug)));
    let mut presets: Vec<_> = models.into_iter().map(ModelPreset::from).collect();
    if let Some(preset) = presets.iter_mut().find(|preset| preset.show_in_picker) {
        preset.is_default = true;
    } else if let Some(preset) = presets.first_mut() {
        preset.is_default = true;
    }
    presets
}

pub(crate) fn prepare_catalog(models: Vec<ModelInfo>) -> CoreResult<NormalizedModelCatalog> {
    let nonempty = !models.is_empty();
    let catalog = normalize_model_catalog_with_rejections(models);
    if nonempty && catalog.models.is_empty() {
        return Err(CodexErr::InvalidRequest(
            "nonempty model discovery catalog contained no usable definitions".into(),
        ));
    }
    Ok(catalog)
}

/// A genuinely empty catalog is meaningful, but a nonempty catalog whose rows
/// all fail capability validation must not replace the last good snapshot.
/// Raw rows are retained on disk so quarantine can be rebuilt on cache load.
pub(crate) fn validate_catalog_capabilities(models: &[ModelInfo]) -> Result<(), String> {
    let Some((first, rest)) = models.split_first() else {
        return Ok(());
    };
    match first.validate_capabilities() {
        Err(error) if !rest.iter().any(|model| model.validate_capabilities().is_ok()) => Err(error),
        _ => Ok(()),
    }
}

pub(crate) struct NormalizedModelCatalog {
    pub(crate) models: Vec<ModelInfo>,
    pub(crate) rejected_slugs: std::collections::BTreeSet<String>,
}

fn normalize_model_catalog_with_rejections(models: Vec<ModelInfo>) -> NormalizedModelCatalog {
    let mut by_slug = std::collections::BTreeMap::<String, Option<ModelInfo>>::new();
    for model in models {
        if let Err(error) = model.validate_capabilities() {
            tracing::warn!(
                target: "codex_models_manager::manager",
                %error,
                "quarantining invalid model capabilities"
            );
            by_slug.insert(model.slug.clone(), None);
            continue;
        }
        match by_slug.entry(model.slug.clone()) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(Some(model));
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                entry.insert(None);
            }
        }
    }
    let mut normalized = NormalizedModelCatalog {
        models: Vec::new(),
        rejected_slugs: std::collections::BTreeSet::new(),
    };
    for (slug, model) in by_slug {
        if let Some(model) = model {
            normalized.models.push(model);
        } else {
            tracing::warn!(
                target: "codex_models_manager::manager",
                %slug,
                "quarantining rejected model definitions"
            );
            normalized.rejected_slugs.insert(slug);
        }
    }
    normalized
}

pub(crate) fn select_model_info_with_rejections<'a>(
    model: &str,
    candidates: &'a [ModelInfo],
    rejected_slugs: &std::collections::BTreeSet<String>,
) -> Result<Option<&'a ModelInfo>, ()> {
    if rejected_slugs.contains(model) {
        return Err(());
    }
    Ok(candidates.iter().find(|candidate| candidate.slug == model))
}

pub(crate) fn default_model_from_available(
    available: impl AsRef<[ModelPreset]>,
) -> CoreResult<String> {
    let available = available.as_ref();
    available
        .iter()
        .find(|model| model.is_default)
        .map(|model| model.model.clone())
        .ok_or_else(|| CodexErr::Fatal(
            "ChatGPT Codex catalog does not establish a supported default model".to_string()
        ))
}

pub(crate) fn require_model(
    model: &str,
    selected: Result<Option<ModelInfo>, ()>,
) -> CoreResult<ModelInfo> {
    match selected {
        Ok(Some(info)) => Ok(info),
        Ok(None) => Err(CodexErr::InvalidRequest(format!(
            "model `{model}` is not in the current ChatGPT Codex catalog"
        ))),
        Err(()) => Err(CodexErr::InvalidRequest(format!(
            "model `{model}` was quarantined because its provider metadata is invalid or duplicated"
        ))),
    }
}
