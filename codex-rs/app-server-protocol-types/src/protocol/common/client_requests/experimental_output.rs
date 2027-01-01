//! Owns which experimental fields clients that did not opt in never receive.

use serde_json::value::RawValue;
use serde_json::value::to_raw_value;

use crate::ClientResponsePayload;

impl ClientResponsePayload {
    /// The wire JSON of a large read from which no field has to be removed.
    /// Other replies return `None` and go through `to_projected_result`.
    /// A type listed here must not emit one key twice, because only the parsed
    /// form merges duplicates.
    pub fn to_raw_result(
        &self,
        experimental_api_enabled: bool,
    ) -> Option<serde_json::Result<Box<RawValue>>> {
        Some(match self {
            Self::ThreadRead(response) => to_raw_value(response),
            Self::ThreadResume(response) if experimental_api_enabled => to_raw_value(response),
            Self::ThreadTurnsList(response) => to_raw_value(response),
            Self::ThreadItemsList(response) => to_raw_value(response),
            Self::FsReadFile(response) => to_raw_value(response),
            _ => return None,
        })
    }

    pub(super) fn strip_experimental_output_fields(&self, result: &mut serde_json::Value) {
        fn remove(value: &mut serde_json::Value, field: &str) {
            if let Some(object) = value.as_object_mut() {
                object.remove(field);
            }
        }

        match self {
            Self::ThreadStart(_) | Self::ThreadResume(_) | Self::ThreadFork(_) => {
                remove(result, "runtimeWorkspaceRoots");
            }
            Self::ConfigRead(_) => {
                if let Some(config) = result.get_mut("config") {
                    remove(config, "apps");
                }
            }
            Self::ConfigRequirementsRead(_) => {
                if let Some(requirements) = result.get_mut("requirements") {
                    remove(requirements, "hooks");
                }
            }
            _ => {}
        }
    }
}
