//! Owns gathering the admin requirement layers from every managed source.

use std::io;

use codex_file_system::ExecutorFileSystem;
use codex_protocol::protocol::AskForApproval;
use toml::Value as TomlValue;

use crate::RequirementsLayerEntry;
use crate::config_requirements::RequirementSource;
use super::layer_io::MangedConfigFromFile;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;

/// `managed_config.toml` also limits what the user may choose: its
/// `approval_policy` is the only one allowed.
pub(super) fn requirements_from_managed_config(
    config: &MangedConfigFromFile,
) -> io::Result<RequirementsLayerEntry> {
    let mut table = toml::map::Map::new();
    if let Some(policy) = config.managed_config.get("approval_policy") {
        let policy: AskForApproval = policy.clone().try_into().map_err(|err: toml::de::Error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Failed to parse config requirements as TOML: {err}"),
            )
        })?;
        let allowed = TomlValue::try_from(vec![policy])
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        table.insert("allowed_approval_policies".to_string(), allowed);
    }
    Ok(RequirementsLayerEntry::from_toml_value(
        RequirementSource::ManagedConfigToml { file: config.file.clone() },
        TomlValue::Table(table),
    ))
}

/// If available, load requirements from the Windows system `requirements.toml`
/// location as a requirements layer.
pub(super) async fn load_requirements_toml(
    fs: &dyn ExecutorFileSystem,
    requirements_toml_file: &AbsolutePathBuf,
) -> io::Result<Option<RequirementsLayerEntry>> {
    let requirements_toml_file_uri = PathUri::from_abs_path(requirements_toml_file);
    match fs
        .read_file_text(&requirements_toml_file_uri)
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
