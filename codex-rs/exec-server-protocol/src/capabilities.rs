use serde::Deserialize;
use serde::Serialize;

/// Operation names used by the native advisory capability manifest.
pub const EXEC_METHOD: &str = "process/start";
pub const EXEC_OWNED_METHOD: &str = "process/startOwned";
pub const EXEC_READ_METHOD: &str = "process/read";
pub const EXEC_WRITE_METHOD: &str = "process/write";
pub const EXEC_CLOSE_STDIN_METHOD: &str = "process/closeStdin";
pub const EXEC_SIGNAL_METHOD: &str = "process/signal";
pub const EXEC_TERMINATE_METHOD: &str = "process/terminate";
pub const CAPABILITY_MANIFEST_METHOD: &str = "environment/capabilities";
pub const CAPABILITY_MANIFEST_VERSION: u32 = 1;
pub const LOOKUP_EXECUTABLE_METHOD: &str = "environment/lookupExecutable";
pub const LOOKUP_EXECUTABLES_METHOD: &str = "environment/lookupExecutables";
pub const FS_LOOKUP_BATCH_METHOD: &str = "fs/lookupBatch";
pub const FS_READ_FILE_METHOD: &str = "fs/readFile";
pub const FS_READ_FILE_BOUNDED_METHOD: &str = "fs/readFileBounded";
pub const FS_WRITE_FILE_METHOD: &str = "fs/writeFile";
pub const FS_CREATE_DIRECTORY_METHOD: &str = "fs/createDirectory";
pub const FS_GET_METADATA_METHOD: &str = "fs/getMetadata";
pub const FS_CANONICALIZE_METHOD: &str = "fs/canonicalize";
pub const FS_READ_DIRECTORY_METHOD: &str = "fs/readDirectory";
pub const FS_WALK_METHOD: &str = "fs/walk";
pub const FS_REMOVE_METHOD: &str = "fs/remove";
pub const FS_COPY_METHOD: &str = "fs/copy";
pub const FS_MUTATE_FILE_IF_MATCHES_METHOD: &str = "fs/mutateFileIfMatches";
pub const FS_READ_FILE_RANGE_METHOD: &str = "fs/readFileRange";
pub const FS_CHECKSUM_FILE_METHOD: &str = "fs/checksumFile";

/// A backend-scoped support snapshot, not an authorization or an execution receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityManifest {
    pub schema_version: u32,
    pub backend: String,
    /// Process incarnation, shared across connections to the same backend.
    pub backend_id: String,
    pub backend_version: String,
    /// Opaque fingerprint of the backend's effective runtime configuration.
    pub configuration_revision: String,
    /// Binds the version, backend identity, configuration and supported methods.
    pub revision: String,
    /// Registered request methods only; per-call constraints still apply.
    pub methods: Vec<String>,
    /// False for a partial inventory: omitted operations are unknown, not unsupported.
    #[serde(default = "complete_method_inventory")]
    pub methods_complete: bool,
}

fn complete_method_inventory() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilitySupport {
    Supported,
    Unsupported,
    Unknown,
}

impl CapabilityManifest {
    fn has_current_schema(&self) -> bool {
        self.schema_version == CAPABILITY_MANIFEST_VERSION
    }

    /// Method-level support only. Execution must still validate parameters and permissions.
    pub fn method_support(&self, method: &str) -> CapabilitySupport {
        if !self.has_current_schema() {
            CapabilitySupport::Unknown
        } else if self.methods.iter().any(|registered| registered == method) {
            CapabilitySupport::Supported
        } else if self.methods_complete {
            CapabilitySupport::Unsupported
        } else {
            CapabilitySupport::Unknown
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CapabilityQuery {
    /// Empty enumerates known methods. Names are exact, case-sensitive operation IDs.
    #[serde(default)]
    pub methods: Vec<String>,
}

impl CapabilityQuery {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.methods.len() > 64
            || self.methods.iter().any(|method| {
                method.is_empty() || method.len() > 128 || method.chars().any(char::is_control)
            })
        {
            return Err(
                "capability queries accept at most 64 operation IDs, each 1-128 bytes without control characters",
            );
        }
        Ok(())
    }
}

/// Advisory, point-in-time evidence. Missing legacy metadata is explicitly unknown.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityReport {
    pub schema_version: u32,
    pub manifest: Option<CapabilityManifest>,
    pub inventory_complete: bool,
    pub operations: std::collections::BTreeMap<String, CapabilitySupport>,
}

impl CapabilityReport {
    pub fn new(manifest: Option<CapabilityManifest>, query: CapabilityQuery) -> Self {
        let operations = if query.methods.is_empty() {
            manifest
                .as_ref()
                .map(|manifest| {
                    let support = if manifest.has_current_schema() {
                        CapabilitySupport::Supported
                    } else {
                        CapabilitySupport::Unknown
                    };
                    manifest
                        .methods
                        .iter()
                        .cloned()
                        .map(|method| (method, support))
                        .collect()
                })
                .unwrap_or_default()
        } else {
            query
                .methods
                .into_iter()
                .map(|method| {
                    let support = manifest
                        .as_ref()
                        .map_or(CapabilitySupport::Unknown, |manifest| {
                            manifest.method_support(&method)
                        });
                    (method, support)
                })
                .collect()
        };
        Self {
            schema_version: CAPABILITY_MANIFEST_VERSION,
            inventory_complete: manifest.as_ref().is_some_and(|manifest| {
                manifest.has_current_schema() && manifest.methods_complete
            }),
            manifest,
            operations,
        }
    }
}
