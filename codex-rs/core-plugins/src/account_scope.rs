//! Owns the identity that partitions cached ChatGPT answers, read from the current auth.

use codex_connectors::account_snapshot::ChatgptAccountScope;
use codex_login::CodexAuth;

pub fn chatgpt_account_scope(
    chatgpt_base_url: &str,
    auth: Option<&CodexAuth>,
) -> ChatgptAccountScope {
    ChatgptAccountScope {
        chatgpt_base_url: chatgpt_base_url.to_string(),
        account_id: auth.and_then(CodexAuth::get_account_id),
        chatgpt_user_id: auth.and_then(CodexAuth::get_chatgpt_user_id),
        is_workspace_account: auth.is_some_and(CodexAuth::is_workspace_account),
    }
}
