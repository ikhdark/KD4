#![deny(clippy::print_stdout, clippy::print_stderr)]
use crate::ToolSpec;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;
use std::sync::Arc;
use std::sync::OnceLock;

/// Immutable, model-visible tool schema data shared by prompt construction,
/// request serialization, accounting, and retries.
#[derive(Debug)]
pub struct ToolSchemaArtifact {
    specs: Arc<[ToolSpec]>,
    serialized: Arc<[u8]>,
    responses_api_tools: OnceLock<Option<Arc<[Value]>>>,
    digest: [u8; 32],
    has_request_user_input: bool,
    has_wait: bool,
}

impl ToolSchemaArtifact {
    pub fn new(mut specs: Vec<ToolSpec>) -> Self {
        // Order only the effective surface, after permission/exposure gates and
        // collision resolution. Never reorder schema arrays or promote tools.
        // Stable sorts preserve the relative order of any duplicate identities.
        specs.sort_by(|left, right| left.name().cmp(right.name()));
        for spec in &mut specs {
            if let ToolSpec::Namespace(namespace) = spec {
                namespace.tools.sort_by(|left, right| match (left, right) {
                    (
                        crate::ResponsesApiNamespaceTool::Function(left),
                        crate::ResponsesApiNamespaceTool::Function(right),
                    ) => left.name.cmp(&right.name),
                });
            }
        }
        let specs: Arc<[ToolSpec]> = specs.into();
        let serialized: Arc<[u8]> = serde_json::to_vec(specs.as_ref())
            .unwrap_or_default()
            .into();
        // The built-ins use plain function identities. A namespace container
        // or a namespaced callable with the same leaf name is not that identity.
        let has_plain_function = |name: &str| {
            specs
                .iter()
                .any(|spec| matches!(spec, ToolSpec::Function(tool) if tool.name == name))
        };
        Self {
            has_request_user_input: has_plain_function(
                crate::builtin_specs::REQUEST_USER_INPUT_TOOL_NAME,
            ),
            has_wait: has_plain_function(codex_code_mode_protocol::WAIT_TOOL_NAME),
            digest: Sha256::digest(serialized.as_ref()).into(),
            specs,
            serialized,
            responses_api_tools: OnceLock::new(),
        }
    }

    pub fn specs(&self) -> &[ToolSpec] {
        &self.specs
    }

    pub fn serialized(&self) -> &[u8] {
        &self.serialized
    }

    /// Reuse the immutable wire surface across Responses request construction.
    /// Decode the artifact bytes at most once, and only when a consumer needs
    /// JSON values instead of the bytes used for accounting and the digest.
    pub fn responses_api_tools(&self) -> Result<Arc<[Value]>, serde_json::Error> {
        if let Some(tools) = self.responses_api_tools.get_or_init(|| {
            serde_json::from_slice::<Vec<Value>>(&self.serialized)
                .ok()
                .map(Arc::from)
        }) {
            return Ok(Arc::clone(tools));
        }
        // Preserve the existing request-time serialization error if initial
        // artifact serialization could not produce a JSON array.
        crate::tool_spec::create_tools_json_for_responses_api(&self.specs).map(Arc::from)
    }

    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }

    pub fn has_request_user_input(&self) -> bool {
        self.has_request_user_input
    }

    pub fn has_wait(&self) -> bool {
        self.has_wait
    }
}

impl Default for ToolSchemaArtifact {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}
