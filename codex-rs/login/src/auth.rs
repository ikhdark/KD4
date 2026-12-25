pub mod default_client;
pub mod error;
mod storage;

mod manager;
mod refresh;
mod revoke;
mod request_deadline;

pub use error::RefreshTokenFailedError;
pub use error::RefreshTokenFailedReason;
pub use manager::*;
pub use refresh::REFRESH_TOKEN_URL_OVERRIDE_ENV_VAR;
pub use revoke::REVOKE_TOKEN_URL_OVERRIDE_ENV_VAR;

// Shared OAuth client for login, refresh and revocation.
pub const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
