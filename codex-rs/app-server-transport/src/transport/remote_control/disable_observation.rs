//! Owns the observations of a disable request that has an identity to report.

use codex_protocol::timing::observations;
use codex_protocol::timing::observations::Span;
use serde_json::Value;
use serde_json::json;

const DISABLE_KIND: &str = "remote_control_disable";
const ACCOUNT_CAPTURED_KIND: &str = "remote_control_disable_account_captured";
const PERSISTENCE_STARTED_KIND: &str = "remote_control_disable_persistence_started";
const COMMITTED_OUTCOME: &str = "committed";

// Observations of the actual disable owner, not public send clocks. Full
// digests bind the private workload's request/account identities without
// recording credentials, account names or message bodies.
pub(super) struct DisableObservation {
    span: Span,
    request_digest: String,
}

impl DisableObservation {
    pub(super) fn new(request_id: Option<&str>) -> Option<Self> {
        let request_id = request_id?;
        if !observations::runtime_async_enabled() {
            return None;
        }
        let request_digest = digest(request_id);
        let span = Span::start_queued(DISABLE_KIND, "", "", &request_digest, Value::Null);
        Some(Self { span, request_digest })
    }

    pub(super) fn account_captured(&self, account_id: &str) {
        self.record(ACCOUNT_CAPTURED_KIND, account_id);
    }

    /// Both the RPC gate and the persistence lock are held.
    pub(super) fn persistence_started(&self, account_id: &str) {
        self.record(PERSISTENCE_STARTED_KIND, account_id);
    }

    /// A disable that fails before this closes as abandoned.
    pub(super) fn committed(self, account_id: &str) {
        self.span.finish(COMMITTED_OUTCOME, account_facts(account_id));
    }

    fn record(&self, kind: &str, account_id: &str) {
        let _ = observations::enqueue_runtime(
            kind, "", "", &self.request_digest, account_facts(account_id),
        );
    }
}

fn account_facts(account_id: &str) -> Value {
    json!({ "account_sha256": digest(account_id) })
}

fn digest(identity: &str) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(identity.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
