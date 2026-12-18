//! Stable prompt component identities, request measurements and ordered fingerprints.

use super::StableContextDisposition;
use super::StableContextKind;
use codex_utils_output_truncation::approx_token_count;
use sha2::Digest;
use sha2::Sha256;
use std::sync::Arc;

const STABLE_CONTEXT_CONTRACT_VERSION: u16 = 2;
const STABLE_CONTEXT_HASH_DOMAIN: &[u8] = b"codex.stable-context.component.v1";
const STABLE_CONTEXT_MANIFEST_HASH_DOMAIN: &[u8] = b"codex.stable-context.manifest.v1";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StableContextIdentity {
    pub contract_version: u16,
    pub semantic_id: String,
    pub content_hash: [u8; 32],
    pub serialized_bytes: u64,
    pub approx_tokens: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StableContextComponent {
    pub kind: StableContextKind,
    pub identity: StableContextIdentity,
    pub active: bool,
    pub disposition: StableContextDisposition,
    pub local_reused: bool,
}

/// Measured base policy and tool declarations, independent of mutable history.
/// These components describe the prompt; they do not supply instructions.
#[derive(Debug)]
pub struct RequestScaffoldPrefix(Vec<StableContextComponent>);

impl RequestScaffoldPrefix {
    pub fn new(
        model_slug: &str,
        base_instructions: &str,
        tool_schemas: &[u8],
        has_request_user_input: bool,
        has_wait: bool,
    ) -> Self {
        let mut components = Vec::with_capacity(4);
        components.push(base_component(model_slug, base_instructions));
        components.push(component_from_bytes(
            StableContextKind::ToolSchemas,
            "tool_schemas",
            tool_schemas,
            true,
            StableContextDisposition::Unchanged,
            None,
        ));
        static REQUEST_USER_INPUT: std::sync::OnceLock<StableContextComponent> =
            std::sync::OnceLock::new();
        static WAIT: std::sync::OnceLock<StableContextComponent> = std::sync::OnceLock::new();
        if has_request_user_input {
            let marker = REQUEST_USER_INPUT.get_or_init(|| {
                component_from_bytes(
                    StableContextKind::RequestUserInput,
                    "request_user_input_available",
                    b"request_user_input",
                    true,
                    StableContextDisposition::Unchanged,
                    Some((0, 0)),
                )
            });
            components.push(marker.clone());
        }
        if has_wait {
            let marker = WAIT.get_or_init(|| {
                component_from_bytes(
                    StableContextKind::Wait,
                    "wait_available",
                    b"wait",
                    true,
                    StableContextDisposition::Unchanged,
                    Some((0, 0)),
                )
            });
            components.push(marker.clone());
        }
        Self(components)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StableContextManifest {
    pub(super) components: Arc<[StableContextComponent]>,
    // Transformation history is not an assembled-prompt component namespace.
    // Keep it separate so retired slots cannot overwrite active-tail identities.
    filtering_receipts: Arc<[StableContextComponent]>,
    fingerprint: [u8; 32],
    projection_enabled: bool,
    fail_open: bool,
}

impl StableContextManifest {
    pub fn components(&self) -> &[StableContextComponent] {
        &self.components
    }

    pub fn filtering_receipts(&self) -> &[StableContextComponent] {
        &self.filtering_receipts
    }

    pub fn with_filtering_receipts(mut self, receipts: Arc<[StableContextComponent]>) -> Self {
        self.filtering_receipts = receipts;
        self
    }

    /// Attach request-specific transformation receipts without copying them or
    /// making them part of the reusable scaffold identity.
    pub fn with_filtering_receipts_from(self, source: &Self) -> Self {
        self.with_filtering_receipts(Arc::clone(&source.filtering_receipts))
    }

    pub fn fingerprint(&self) -> [u8; 32] {
        self.fingerprint
    }

    pub fn projection_enabled(&self) -> bool {
        self.projection_enabled
    }

    pub fn fail_open(&self) -> bool {
        self.fail_open
    }

    pub fn active_content_hash(&self, kind: StableContextKind) -> Option<[u8; 32]> {
        let mut matches = self
            .components
            .iter()
            .filter(|component| component.active && component.kind == kind);
        let hash = matches.next()?.identity.content_hash;
        matches.next().is_none().then_some(hash)
    }

    pub fn projected_bytes(&self) -> u64 {
        self.components
            .iter()
            .filter(|component| component.active)
            .map(|component| component.identity.serialized_bytes)
            .fold(0_u64, u64::saturating_add)
    }

    pub fn projected_tokens(&self) -> i64 {
        self.components
            .iter()
            .filter(|component| component.active)
            .map(|component| component.identity.approx_tokens)
            .fold(0_i64, i64::saturating_add)
    }

    pub fn with_local_reused(&self, local_reused: bool) -> Self {
        if self
            .components
            .iter()
            .all(|component| component.local_reused == local_reused)
        {
            return self.clone();
        }
        let mut components = self.components.to_vec();
        for component in &mut components {
            component.local_reused = local_reused;
        }
        Self {
            components: components.into(),
            fingerprint: self.fingerprint,
            filtering_receipts: Arc::clone(&self.filtering_receipts),
            projection_enabled: self.projection_enabled,
            fail_open: self.fail_open,
        }
    }

    /// Combine the invariant measurements with current context. The returned
    /// counts cover incoming history only. Its receipts attach at dispatch.
    pub fn with_request_scaffold(
        &self,
        repository: Option<([u8; 32], bool, bool)>,
        prefix: &RequestScaffoldPrefix,
        prefix_reused: bool,
    ) -> (Self, u64, i64) {
        let (history_bytes, history_tokens, signed_repository_tokens) = self
            .components
            .iter()
            .filter(|component| component.active)
            .fold((0_u64, 0_i64, false), |(bytes, tokens, signed_repo), component| {
                (
                    bytes.saturating_add(component.identity.serialized_bytes),
                    tokens.saturating_add(component.identity.approx_tokens),
                    signed_repo
                        || (component.identity.approx_tokens < 0
                            && component.kind == StableContextKind::Repository),
                )
            });
        // Repository identity replacement can reorder its components. The
        // order matters only for signed estimates under saturating addition.
        let history_tokens = if signed_repository_tokens && repository.is_some() {
            self.with_repository_identity(repository).projected_tokens()
        } else {
            history_tokens
        };
        let mut components = Vec::with_capacity(self.components.len() + prefix.0.len());
        components.extend(self.components.iter().cloned());
        if let Some(repository) = repository {
            apply_repository_identity(&mut components, repository);
        }
        components.extend(prefix.0.iter().cloned().map(|mut component| {
            component.local_reused = prefix_reused;
            component
        }));
        (
            Self::from_components(components, self.projection_enabled, self.fail_open),
            history_bytes,
            history_tokens,
        )
    }

    pub fn with_base_model(&self, model_slug: &str, base_instructions: &str) -> Self {
        let mut components = self.components.to_vec();
        components.push(base_component(model_slug, base_instructions));
        Self::from_components(components, self.projection_enabled, self.fail_open)
            .with_filtering_receipts(Arc::clone(&self.filtering_receipts))
    }

    pub fn with_repository_identity(
        &self,
        repository: Option<([u8; 32], bool, bool)>,
    ) -> Self {
        let Some(repository) = repository else {
            return self.clone();
        };
        let mut components = self.components.to_vec();
        apply_repository_identity(&mut components, repository);
        Self::from_components(components, self.projection_enabled, self.fail_open)
            .with_filtering_receipts(Arc::clone(&self.filtering_receipts))
    }

    pub fn add_component_bytes(
        &self,
        kind: StableContextKind,
        semantic_key: &str,
        bytes: &[u8],
    ) -> Self {
        let mut components = self.components.to_vec();
        components.push(component_from_bytes(
            kind,
            semantic_key,
            bytes,
            true,
            StableContextDisposition::Unchanged,
            None,
        ));
        Self::from_components(components, self.projection_enabled, self.fail_open)
            .with_filtering_receipts(Arc::clone(&self.filtering_receipts))
    }

    pub fn add_measured_component(
        &self,
        kind: StableContextKind,
        semantic_key: &str,
        identity_bytes: &[u8],
        serialized_bytes: u64,
        approx_tokens: i64,
    ) -> Self {
        let mut components = self.components.to_vec();
        let component = component_from_bytes(
            kind,
            semantic_key,
            identity_bytes,
            true,
            StableContextDisposition::Unchanged,
            Some((serialized_bytes, approx_tokens)),
        );
        components.push(component);
        Self::from_components(components, self.projection_enabled, self.fail_open)
            .with_filtering_receipts(Arc::clone(&self.filtering_receipts))
    }

    /// Inserts the request-dynamic history measurement without rebuilding the
    /// immutable stable-prefix identity. `DynamicHistory` is deliberately
    /// excluded from [`manifest_fingerprint`], so retaining the already-computed
    /// fingerprint and canonical component ordering is equivalent to
    /// `add_measured_component` while avoiding another stable-manifest hash.
    pub fn add_dynamic_history(
        &self,
        identity_bytes: &[u8],
        serialized_bytes: u64,
        approx_tokens: i64,
    ) -> Self {
        debug_assert!(
            self.components
                .iter()
                .all(|component| component.kind != StableContextKind::DynamicHistory),
            "request scaffold must not contain dynamic history"
        );
        let component = component_from_bytes(
            StableContextKind::DynamicHistory,
            "dynamic_history",
            identity_bytes,
            true,
            StableContextDisposition::Unchanged,
            Some((serialized_bytes, approx_tokens)),
        );
        let mut components = self.components.to_vec();
        let index = components
            .partition_point(|component| component.kind < StableContextKind::DynamicHistory);
        components.insert(index, component);
        Self {
            components: components.into(),
            fingerprint: self.fingerprint,
            filtering_receipts: Arc::clone(&self.filtering_receipts),
            projection_enabled: self.projection_enabled,
            fail_open: self.fail_open,
        }
    }

    pub(super) fn from_components(
        mut components: Vec<StableContextComponent>,
        projection_enabled: bool,
        fail_open: bool,
    ) -> Self {
        // Preserve message order in the fingerprint; the component listing
        // remains sorted for stable diagnostics.
        let fingerprint = manifest_fingerprint(&components, projection_enabled, fail_open);
        components.sort_by(|left, right| {
            left.kind
                .cmp(&right.kind)
                .then_with(|| left.identity.semantic_id.cmp(&right.identity.semantic_id))
                .then_with(|| left.identity.content_hash.cmp(&right.identity.content_hash))
                .then_with(|| left.active.cmp(&right.active))
        });
        Self {
            components: components.into(),
            fingerprint,
            filtering_receipts: Arc::from([]),
            projection_enabled,
            fail_open,
        }
    }
}

fn apply_repository_identity(
    components: &mut [StableContextComponent],
    (identity, local_reused, semantic_replacement): ([u8; 32], bool, bool),
) {
    let semantic_id = format!("repository:v1:{}", short_hash(&identity));
    for component in components {
        if component.kind == StableContextKind::Repository && component.active {
            component.identity.semantic_id.clone_from(&semantic_id);
            component.local_reused = local_reused;
            if semantic_replacement {
                component.disposition = StableContextDisposition::Replaced;
            }
        }
    }
}

pub(super) fn component_from_text(
    kind: StableContextKind,
    semantic_key: &str,
    text: &str,
    active: bool,
    disposition: StableContextDisposition,
) -> StableContextComponent {
    component_from_bytes(
        kind,
        semantic_key,
        text.as_bytes(),
        active,
        disposition,
        None,
    )
}

fn base_component(model_slug: &str, base_instructions: &str) -> StableContextComponent {
    let mut component = component_from_text(
        StableContextKind::BaseModel,
        "base_model",
        base_instructions,
        true,
        StableContextDisposition::Unchanged,
    );
    component.identity.semantic_id = semantic_id(
        StableContextKind::BaseModel,
        &[model_slug.as_bytes(), &component.identity.content_hash],
    );
    component
}

fn component_from_bytes(
    kind: StableContextKind,
    semantic_key: &str,
    bytes: &[u8],
    active: bool,
    disposition: StableContextDisposition,
    measurement: Option<(u64, i64)>,
) -> StableContextComponent {
    let content_hash: [u8; 32] = Sha256::digest(bytes).into();
    let (serialized_bytes, approx_tokens) = measurement.unwrap_or_else(|| {
        (
            u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            i64::try_from(approx_token_count(
                std::str::from_utf8(bytes).unwrap_or_default(),
            ))
            .unwrap_or(i64::MAX),
        )
    });
    StableContextComponent {
        kind,
        identity: StableContextIdentity {
            contract_version: STABLE_CONTEXT_CONTRACT_VERSION,
            semantic_id: semantic_id(kind, &[semantic_key.as_bytes(), &content_hash]),
            content_hash,
            serialized_bytes,
            approx_tokens,
        },
        active,
        disposition,
        local_reused: false,
    }
}

pub(super) fn semantic_id(kind: StableContextKind, parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(STABLE_CONTEXT_HASH_DOMAIN);
    hasher.update(STABLE_CONTEXT_CONTRACT_VERSION.to_be_bytes());
    hasher.update(kind.as_str().as_bytes());
    for part in parts {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    format!("{}:v1:{}", kind.as_str(), short_hash(&digest))
}

fn manifest_fingerprint(
    components: &[StableContextComponent],
    projection_enabled: bool,
    fail_open: bool,
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(STABLE_CONTEXT_MANIFEST_HASH_DOMAIN);
    hasher.update([u8::from(projection_enabled), u8::from(fail_open)]);
    for component in components {
        if component.kind == StableContextKind::DynamicHistory {
            continue;
        }
        hasher.update(component.kind.as_str().as_bytes());
        hasher.update(component.identity.semantic_id.as_bytes());
        hasher.update(component.identity.content_hash);
        hasher.update([u8::from(component.active)]);
    }
    hasher.finalize().into()
}

pub fn short_hash(hash: &[u8; 32]) -> String {
    hash[..12]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
