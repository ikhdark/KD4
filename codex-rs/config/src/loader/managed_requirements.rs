//! Owns gathering the admin requirement layers from every managed source.

use std::io;

use codex_file_system::ExecutorFileSystem;
use codex_protocol::protocol::AskForApproval;
use serde::Deserialize;
use toml::Value as TomlValue;

use crate::RequirementsLayerEntry;
use crate::config_requirements::RequirementSource;
use super::layer_io::LoadedConfigLayers;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;

pub(super) fn requirements_layers_from_legacy_scheme(
    loaded_config_layers: &LoadedConfigLayers,
) -> io::Result<Vec<RequirementsLayerEntry>> {
    let Some(config) = &loaded_config_layers.managed_config else {
        return Ok(Vec::new());
    };
    let fields = ["approval_policy"].into_iter()
        .filter_map(|key| config.managed_config.get(key).map(|value| (key.to_owned(), value.clone())))
        .collect();
    let legacy_config: LegacyManagedConfigToml = TomlValue::Table(fields)
        .try_into().map_err(|err: toml::de::Error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Failed to parse config requirements as TOML: {err}"),
            )
        })?;
    Ok(vec![RequirementsLayerEntry::from_toml_value(
        RequirementSource::LegacyManagedConfigTomlFromFile { file: config.file.clone() },
        legacy_requirements_to_toml_value(legacy_config)?,
    )])
}

fn legacy_requirements_to_toml_value(legacy: LegacyManagedConfigToml) -> io::Result<TomlValue> {
    let LegacyManagedConfigToml {
        approval_policy,
    } = legacy;
    let mut table = toml::map::Map::new();
    if let Some(approval_policy) = approval_policy {
        table.insert(
            "allowed_approval_policies".to_string(),
            toml_value_from_serializable(vec![approval_policy])?,
        );
    }
    Ok(TomlValue::Table(table))
}

fn toml_value_from_serializable<T: serde::Serialize>(value: T) -> io::Result<TomlValue> {
    TomlValue::try_from(value).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// The legacy mechanism for specifying admin-enforced configuration is to read
/// from `%ProgramData%\OpenAI\Codex\managed_config.toml`, which has the same
/// structure as `config.toml` where fields like `approval_policy` can specify
/// exactly one value rather than a list of allowed values.
///
/// If present, re-interpret `managed_config.toml` as a `requirements.toml`
/// where each specified field is treated as a constraint. Most fields allow
/// only the specified value.
#[derive(Deserialize, Debug, Clone, Default, PartialEq)]
struct LegacyManagedConfigToml {
    approval_policy: Option<AskForApproval>,
}

/// If available, load requirements from the Windows system `requirements.toml`
/// location as a requirements layer.
pub async fn load_requirements_toml(
    fs: &dyn ExecutorFileSystem,
    requirements_toml_file: &AbsolutePathBuf,
) -> io::Result<Option<RequirementsLayerEntry>> {
    let requirements_toml_file_uri = PathUri::from_abs_path(requirements_toml_file);
    match fs
        .read_file_text(&requirements_toml_file_uri, /*sandbox*/ None)
        .await
    {
        Ok(contents) => {
            let requirements_parent = requirements_toml_file.parent().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "Requirements file {} has no parent directory",
                        requirements_toml_file.as_ref().display()
                    ),
                )
            })?;
            let base_dir = AbsolutePathBuf::from_absolute_path(requirements_parent)?;
            Ok(Some(
                RequirementsLayerEntry::from_toml(
                    RequirementSource::SystemRequirementsToml {
                        file: requirements_toml_file.clone(),
                    },
                    contents,
                )
                .with_base_dir(base_dir),
            ))
        }
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                Err(io::Error::new(
                    e.kind(),
                    format!(
                        "Failed to read requirements file {}: {e}",
                        requirements_toml_file.as_path().display(),
                    ),
                ))
            } else {
                Ok(None)
            }
        }
    }
}
