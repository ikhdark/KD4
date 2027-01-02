/// Account anchor of a dispatched request. Never print it in retry diagnostics.
#[derive(Clone, PartialEq, Eq)]
pub struct AccountChangeIdentity(String);

impl AccountChangeIdentity {
    pub fn from_auth(auth: &codex_login::CodexAuth) -> Option<Self> {
        // Refreshing credentials for the same account does not reset its usage limit.
        auth.get_account_id().map(Self)
    }

    /// Stable across credential refreshes. Never export account IDs or combine
    /// different seats of the same workspace in the offline quota history.
    pub(crate) fn quota_scope(&self, auth: &codex_login::CodexAuth) -> Option<String> {
        use sha2::{Digest, Sha256};
        let user = auth.get_chatgpt_user_id()?;
        if self.0.trim().is_empty() || user.trim().is_empty() {
            return None;
        }
        let mut hash = Sha256::new();
        hash.update(b"KD4-QUOTA-SCOPE-V1\0");
        hash.update([u8::from(auth.is_fedramp_account())]);
        for id in [self.as_str(), user.as_str()] {
            hash.update((id.len() as u64).to_be_bytes());
            hash.update(id.as_bytes());
        }
        Some(hex::encode(hash.finalize()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}
