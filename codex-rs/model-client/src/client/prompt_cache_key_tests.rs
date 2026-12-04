use super::*;
use crate::responses_metadata::CodexResponsesRequestKind;
use codex_client::HttpTransport;
use codex_client::Request;
use codex_client::Response;
use codex_client::StreamResponse;
use codex_http_client::OutboundProxyPolicy;
use codex_model_provider_info::ProviderKind;
use serde_json::Value;
use std::process::Command;
use tokio::net::TcpListener;
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::handshake::server::Request as WebSocketRequest;
use tokio_tungstenite::tungstenite::handshake::server::Response as WebSocketResponse;

const EXPECTED_KEY: &str = "KD4_TEST_EXPECTED_KDR_PROMPT_CACHE_KEY";
const ARM_A: &str = "kdr-00000000-0000-4000-8000-000000000001";
const ARM_B: &str = "kdr-00000000-0000-4000-8000-000000000002";

#[test]
fn kdr_cache_key_wire_contract() {
    // Use child-process environments, not process-wide mutation during parallel tests.
    for (provided, expected) in [
        (None, ""),
        (Some(ARM_A), ARM_A),
        (Some(ARM_B), ARM_B),
        (Some("embedded space"), ""),
    ] {
        let mut child = Command::new(std::env::current_exe().unwrap());
        child.args([
            "--exact",
            "client::prompt_cache_key_tests::kdr_cache_key_wire_child",
        ]);
        child.env(EXPECTED_KEY, expected);
        match provided {
            Some(value) => child.env(KDR_PROMPT_CACHE_KEY, value),
            None => child.env_remove(KDR_PROMPT_CACHE_KEY),
        };
        let output = child.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "KDR cache key case {provided:?} failed:\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr),
        );
    }
}

#[tokio::test]
async fn kdr_cache_key_wire_child() {
    let Ok(expected) = std::env::var(EXPECTED_KEY) else {
        // This case runs only in a child of kdr_cache_key_wire_contract.
        return;
    };
    let expected = (!expected.is_empty()).then_some(expected.as_str());

    let chatgpt = codex_model_provider_info::CHATGPT_CODEX_BASE_URL;
    let public_api = "https://api.openai.com/v1";
    for (base_url, kind, key) in [
        (chatgpt, ProviderKind::OpenAi, expected),
        (public_api, ProviderKind::OpenAi, None),
        (chatgpt, ProviderKind::Custom, None),
    ] {
        let mut provider = ModelProviderInfo::create_openai_provider(Some(base_url.to_owned()));
        provider.kind = kind;
        provider.requires_openai_auth = false;
        provider.env_http_headers = None;
        let mut client = ModelClient::new(
            None,
            AgentIdentityAuthPolicy::JwtOnly,
            ThreadId::new(),
            provider,
            SessionSource::Exec,
            "kdr-test".to_owned(),
            None,
            false,
            None,
            None,
            HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        );
        // Preserve the existing named key on fallback; the KDR key must win on the
        // built-in ChatGPT route without changing named-group prompt construction.
        let group = Uuid::from_u128(17);
        let installation = Uuid::from_u128(23);
        Arc::get_mut(&mut client.state).unwrap().exec_cache_group = Some(group);
        let named_key = Uuid::new_v5(&installation, group.as_bytes()).to_string();
        let mut model = ModelInfo::from_public_model_id("test-model".into());
        let instructions = "unchanged KDR wire-test instructions";
        let prompt = Prompt {
            base_instructions: instructions.into(),
            ..Prompt::default()
        };

        // Cloned clients retain the key across fresh per-turn sessions, while
        // unrelated logical identifiers continue to come from each caller.
        for (session_id, thread_id, lite, request_kind) in [
            (
                "session-a",
                "thread-a",
                false,
                CodexResponsesRequestKind::Turn,
            ),
            (
                "session-b",
                "thread-b",
                true,
                CodexResponsesRequestKind::Turn,
            ),
            (
                "session-c",
                "thread-c",
                false,
                CodexResponsesRequestKind::Auxiliary,
            ),
        ] {
            let client = client.clone();
            let mut metadata = CodexResponsesMetadata::new(
                installation.to_string(),
                session_id.to_owned(),
                thread_id.to_owned(),
                "window".to_owned(),
            );
            metadata.request_kind = Some(request_kind);
            model.use_responses_lite = lite;
            let setup = client.current_client_setup().await.unwrap();
            let request = client
                .build_responses_request(
                    &setup,
                    &prompt,
                    &model,
                    None,
                    ReasoningSummaryConfig::None,
                    None,
                    &metadata,
                )
                .await
                .unwrap();
            let default_key = match request_kind {
                CodexResponsesRequestKind::Auxiliary => session_id,
                _ => &named_key,
            };
            let expected_key = key.unwrap_or(default_key);
            let expected_session_header = key.unwrap_or(session_id);
            let transport_session_id = setup.transport_session_id(&request.model, &metadata);

            let websocket_headers = client
                .build_websocket_headers(&metadata, &transport_session_id, false)
                .await;
            let websocket_request = ResponsesWsRequest::ResponseCreate(ResponseCreateWsRequest {
                client_metadata: response_create_client_metadata(
                    Some(client.build_ws_client_metadata(&metadata, lite)),
                    None,
                ),
                ..ResponseCreateWsRequest::from(&request)
            });
            let (handshake, websocket_body) = capture_websocket(
                &setup,
                websocket_headers,
                websocket_request,
            )
            .await;
            assert_headers(&handshake, expected_session_header, thread_id);
            assert_body(&websocket_body, expected_key, session_id, thread_id);
            assert_eq!(websocket_body["type"], "response.create");

            let options = client
                .new_session()
                .build_responses_options(
                    &metadata,
                    transport_session_id,
                    Compression::None,
                    lite,
                    false,
                )
                .await
                .unwrap();
            let captured = StdMutex::new(None);
            let http = ApiResponsesClient::new(
                CaptureHttp(&captured),
                setup.api_provider.clone(),
                setup.api_auth.clone(),
            );
            let stream = http.stream_request(request, options).await.unwrap();
            drop(stream);
            let http = captured.into_inner().unwrap().unwrap();
            assert_eq!(http.url, format!("{base_url}/responses"));
            assert_eq!(http.method, http::Method::POST);
            let body = http.prepare_body_for_send().unwrap().body_bytes();
            let http_body: Value = serde_json::from_slice(&body).unwrap();
            assert_headers(&http.headers, expected_session_header, thread_id);
            assert_body(&http_body, expected_key, session_id, thread_id);
            assert_eq!(http_body["instructions"], websocket_body["instructions"]);
            assert_eq!(http_body["input"], websocket_body["input"]);
            if lite {
                assert!(http_body.get("instructions").is_none());
                assert_eq!(http_body["input"][0]["content"][0]["text"], instructions);
            } else {
                assert_eq!(http_body["instructions"], instructions);
            }
        }
    }
}

/// Select identity against the original endpoint before dialing a disposable
/// receiver. The resolved setup has no user auth; never dial the real provider.
async fn capture_websocket(
    setup: &CurrentClientSetup,
    headers: ApiHeaderMap,
    request: ResponsesWsRequest,
) -> (ApiHeaderMap, Value) {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let mut provider = setup.api_provider.clone();
    provider.base_url = format!("http://{}", listener.local_addr().unwrap());
    let receiver = async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut received_headers = None;
        let mut connection = accept_hdr_async(
            socket,
            |request: &WebSocketRequest, response: WebSocketResponse| {
                received_headers = Some(request.headers().clone());
                Ok(response)
            },
        )
        .await
        .unwrap();
        let frame = connection.next().await.unwrap().unwrap().into_text().unwrap();
        (received_headers.unwrap(), serde_json::from_str(&frame).unwrap())
    };
    let sender = async {
        let factory = HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault);
        let connection = ApiWebSocketResponsesClient::new(provider, setup.api_auth.clone())
            .connect(&factory, headers, ApiHeaderMap::new(), None, None)
            .await
            .unwrap();
        let _stream = connection.stream_request(request, false, None).await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(receiver, sender).0 })
        .await
        .expect("loopback receiver did not observe the handshake and response.create frame")
}

fn assert_headers(headers: &ApiHeaderMap, session_id: &str, thread_id: &str) {
    assert_eq!(headers["session-id"], session_id);
    assert_eq!(headers["thread-id"], thread_id);
    assert_eq!(headers["x-client-request-id"], thread_id);
    assert_eq!(headers[X_CODEX_WINDOW_ID_HEADER], "window");
}

fn assert_body(body: &Value, key: &str, session_id: &str, thread_id: &str) {
    assert_eq!(body["prompt_cache_key"], key);
    assert_eq!(body["client_metadata"]["session_id"], session_id);
    assert_eq!(body["client_metadata"]["thread_id"], thread_id);
    let turn_json = body["client_metadata"][X_CODEX_TURN_METADATA_HEADER]
        .as_str()
        .unwrap();
    let turn: Value = serde_json::from_str(turn_json).unwrap();
    assert_eq!(turn["session_id"], session_id);
    assert_eq!(turn["thread_id"], thread_id);
}

struct CaptureHttp<'a>(&'a StdMutex<Option<Request>>);

impl HttpTransport for CaptureHttp<'_> {
    async fn execute(&self, _: Request) -> std::result::Result<Response, TransportError> {
        unreachable!("Responses must use the streaming transport");
    }

    async fn stream(
        &self,
        request: Request,
    ) -> std::result::Result<StreamResponse, TransportError> {
        assert!(self.0.lock().unwrap().replace(request).is_none());
        Ok(StreamResponse {
            status: StatusCode::OK,
            headers: ApiHeaderMap::new(),
            bytes: Box::pin(futures::stream::empty()),
        })
    }
}
