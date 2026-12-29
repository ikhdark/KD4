//! Owns which experimental fields clients that did not opt in never receive.

use crate::ClientResponsePayload;

impl ClientResponsePayload {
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
