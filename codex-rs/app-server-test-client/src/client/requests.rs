//! Owns the typed requests the test client can send.

use anyhow::Context;
use anyhow::Result;
use codex_app_server_protocol_types::ClientRequest;
use codex_app_server_protocol_types::GetAccountRateLimitsResponse;
use codex_app_server_protocol_types::ModelListParams;
use codex_app_server_protocol_types::ModelListResponse;
use codex_app_server_protocol_types::ThreadDecrementElicitationParams;
use codex_app_server_protocol_types::ThreadDecrementElicitationResponse;
use codex_app_server_protocol_types::ThreadIncrementElicitationParams;
use codex_app_server_protocol_types::ThreadIncrementElicitationResponse;
use codex_app_server_protocol_types::ThreadListParams;
use codex_app_server_protocol_types::ThreadListResponse;
use codex_app_server_protocol_types::ThreadResumeParams;
use codex_app_server_protocol_types::ThreadResumeResponse;
use codex_app_server_protocol_types::ThreadStartParams;
use codex_app_server_protocol_types::ThreadStartResponse;
use codex_app_server_protocol_types::TurnStartParams;
use codex_app_server_protocol_types::TurnStartResponse;

use crate::native_io::WriteWorker;
use super::CodexClient;

impl CodexClient {
    pub(crate) fn thread_start(&mut self, params: ThreadStartParams) -> Result<ThreadStartResponse> {
        if params
            .dynamic_tools
            .as_ref()
            .is_some_and(|tools| !tools.is_empty())
        {
            let warning = "dynamic tools are registered only; this client does not execute dynamic tool calls";
            if let Some(deadline) = self.operation_deadline
                && self.noninteractive
            {
                WriteWorker::new(std::io::stderr(), 1)
                    .write(format!("{warning}\n").into_bytes(), deadline)
                    .context("write dynamic tool registration warning")?;
            } else {
                eprintln!("{warning}");
            }
        }
        let request_id = self.request_id();
        let request = ClientRequest::ThreadStart {
            request_id: request_id.clone(),
            params,
        };

        self.send_request(request, request_id, "thread/start")
    }

    pub(crate) fn thread_resume(&mut self, params: ThreadResumeParams) -> Result<ThreadResumeResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::ThreadResume {
            request_id: request_id.clone(),
            params,
        };

        self.send_request(request, request_id, "thread/resume")
    }

    pub(crate) fn turn_start(&mut self, params: TurnStartParams) -> Result<TurnStartResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::TurnStart {
            request_id: request_id.clone(),
            params,
        };

        self.send_request(request, request_id, "turn/start")
    }

    pub(crate) fn get_account_rate_limits(&mut self) -> Result<GetAccountRateLimitsResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::GetAccountRateLimits {
            request_id: request_id.clone(),
            params: None,
        };

        self.send_request(request, request_id, "account/rateLimits/read")
    }

    pub(crate) fn model_list(&mut self, params: ModelListParams) -> Result<ModelListResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::ModelList {
            request_id: request_id.clone(),
            params,
        };

        self.send_request(request, request_id, "model/list")
    }

    pub(crate) fn thread_list(&mut self, params: ThreadListParams) -> Result<ThreadListResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::ThreadList {
            request_id: request_id.clone(),
            params,
        };

        self.send_request(request, request_id, "thread/list")
    }

    pub(crate) fn thread_increment_elicitation(
        &mut self,
        params: ThreadIncrementElicitationParams,
    ) -> Result<ThreadIncrementElicitationResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::ThreadIncrementElicitation {
            request_id: request_id.clone(),
            params,
        };

        self.send_request(request, request_id, "thread/incrementElicitation")
    }

    pub(crate) fn thread_decrement_elicitation(
        &mut self,
        params: ThreadDecrementElicitationParams,
    ) -> Result<ThreadDecrementElicitationResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::ThreadDecrementElicitation {
            request_id: request_id.clone(),
            params,
        };

        self.send_request(request, request_id, "thread/decrementElicitation")
    }
}
