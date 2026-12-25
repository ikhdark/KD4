//! Owns the ChatGPT login flow of the test client.

use anyhow::Result;
use codex_app_server_protocol_types::AccountLoginCompletedNotification;
use codex_app_server_protocol_types::ClientRequest;
use codex_app_server_protocol_types::LoginAccountResponse;
use codex_app_server_protocol_types::ServerNotification;

use super::CodexClient;

impl CodexClient {
    pub(crate) fn login_account_chatgpt(&mut self) -> Result<LoginAccountResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::LoginAccount {
            request_id: request_id.clone(),
            params: codex_app_server_protocol_types::LoginAccountParams::Chatgpt {
                app_brand: None,
                codex_streamlined_login: false,
                use_hosted_login_success_page: false,
            },
        };

        self.send_request(request, request_id, "account/login/start")
    }

    pub(crate) fn login_account_chatgpt_device_code(&mut self) -> Result<LoginAccountResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::LoginAccount {
            request_id: request_id.clone(),
            params: codex_app_server_protocol_types::LoginAccountParams::ChatgptDeviceCode,
        };

        self.send_request(request, request_id, "account/login/start")
    }

    pub(crate) fn wait_for_account_login_completion(
        &mut self,
        expected_login_id: &str,
    ) -> Result<AccountLoginCompletedNotification> {
        loop {
            let notification = self.next_notification()?;

            if let Ok(server_notification) = ServerNotification::try_from(notification) {
                match server_notification {
                    ServerNotification::AccountLoginCompleted(completion) => {
                        if completion.login_id.as_deref() == Some(expected_login_id) {
                            return Ok(completion);
                        }

                        self.output.line(format_args!(
                            "[ignoring account/login/completed for unexpected login_id: {:?}]",
                            completion.login_id
                        ))?;
                    }
                    ServerNotification::AccountRateLimitsUpdated(snapshot) => {
                        self.output.line(format_args!("< accountRateLimitsUpdated notification: {snapshot:?}"))?;
                    }
                    _ => {}
                }
            }
        }
    }
}
