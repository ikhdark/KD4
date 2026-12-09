/// Account anchor of a dispatched request. Never print it in retry diagnostics.
#[derive(Clone, PartialEq, Eq)]
pub struct AccountChangeIdentity(String);

impl AccountChangeIdentity {
    pub fn from_auth(auth: &codex_login::CodexAuth) -> Option<Self> {
        // Refreshing credentials for the same account does not reset its usage limit.
        auth.get_account_id().map(Self)
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}
