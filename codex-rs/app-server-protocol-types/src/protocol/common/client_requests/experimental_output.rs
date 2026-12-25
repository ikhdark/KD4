//! Owns which experimental fields clients that did not opt in never receive.

use crate::ClientResponsePayload;
use crate::ServerNotification;
use crate::ServerRequest;

// TODO: Avoid hardcoding individual experimental fields here.
// We need a generic outbound compatibility design for stripping or
// otherwise handling experimental server->client payloads.

impl ServerNotification {
    pub fn strip_experimental_output_fields(&mut self) {
        if let Self::ThreadStarted(notification) = self {
            notification.thread.extra = None;
        }
    }
}

impl ServerRequest {
    pub fn strip_experimental_output_fields(&mut self) {
        if let Self::CommandExecutionRequestApproval { params, .. } = self {
            params.additional_permissions = None;
        }
    }
}

impl ClientResponsePayload {
    pub(super) fn strip_experimental_output_fields(&self, result: &mut serde_json::Value) {
        fn remove(value: &mut serde_json::Value, fields: &[&str]) {
            if let Some(object) = value.as_object_mut() {
                for field in fields {
                    object.remove(*field);
                }
            }
        }

        fn strip_thread(container: &mut serde_json::Value) {
            if let Some(thread) = container.get_mut("thread") {
                remove(thread, &["extra"]);
            }
        }

        match self {
            Self::ThreadStart(_) | Self::ThreadResume(_) | Self::ThreadFork(_) => {
                remove(result, &["runtimeWorkspaceRoots"]);
                strip_thread(result);
            }
            Self::ThreadMetadataUpdate(_) | Self::ThreadRead(_) | Self::ThreadRollback(_)
            | Self::ThreadUnarchive(_) => strip_thread(result),
            Self::ThreadList(_) => {
                if let Some(entries) = result.get_mut("data").and_then(serde_json::Value::as_array_mut) {
                    for thread in entries {
                        remove(thread, &["extra"]);
                    }
                }
            }
            Self::ThreadSearch(_) => {
                if let Some(entries) = result.get_mut("data").and_then(serde_json::Value::as_array_mut) {
                    for entry in entries {
                        strip_thread(entry);
                    }
                }
            }
            Self::ConfigRead(_) => {
                if let Some(config) = result.get_mut("config") {
                    remove(config, &["apps"]);
                }
            }
            Self::ConfigRequirementsRead(_) => {
                if let Some(requirements) = result.get_mut("requirements") {
                    remove(requirements, &["hooks", "network"]);
                }
            }
            _ => {}
        }
    }
}
