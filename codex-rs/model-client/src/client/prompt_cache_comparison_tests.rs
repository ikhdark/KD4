use super::*;
use codex_http_client::OutboundProxyPolicy;
use codex_model_provider_info::CHATGPT_CODEX_BASE_URL;
use codex_model_provider_info::ProviderKind;

fn delivery_projection(request: Option<&ResponsesApiRequest>, lite: bool) -> serde_json::Value {
    let clock = ModelAttemptClock {
        started: Instant::now(),
        started_at_us: 0,
        provider_event_at_transport: false,
        websocket_first_message_seen: Arc::default(),
        offsets: Arc::default(),
    };
    if let Some(request) = request {
        clock.record_request_projection(request, lite, None);
    }
    clock.mark_dispatch_ready();
    let mut delivery = ModelStreamDeliveryObserver::new(
        Some(new_attempt_identity("cache-comparison-test")),
        Some(clock.clone()),
        None,
    );
    delivery.publish(true);
    let offsets = clock.offsets.lock().unwrap();
    serde_json::from_str(offsets.stream_delivery_json.as_deref().unwrap()).unwrap()
}

#[tokio::test]
async fn cache_comparison_wire_contract() {
    let mut model = ModelInfo::from_public_model_id("gpt-6.2-sol".into());
    let metadata = CodexResponsesMetadata::new(
        Uuid::from_u128(1).to_string(),
        "session".to_owned(),
        "thread".to_owned(),
        "window".to_owned(),
    );
    let prompt = Prompt::default();
    for (kind, base_url, lite, supported) in [
        (ProviderKind::OpenAi, CHATGPT_CODEX_BASE_URL, true, true),
        (ProviderKind::OpenAi, CHATGPT_CODEX_BASE_URL, false, true),
        (ProviderKind::OpenAi, "https://api.openai.com/v1", false, true),
        (ProviderKind::OpenAi, "https://proxy.invalid/v1", true, false),
        (ProviderKind::Custom, CHATGPT_CODEX_BASE_URL, false, false),
    ] {
        let mut provider = ModelProviderInfo::create_openai_provider(Some(base_url.to_owned()));
        provider.kind = kind;
        provider.requires_openai_auth = false;
        provider.env_http_headers = None;
        let client = ModelClient::new(
            None,
            AgentIdentityAuthPolicy::JwtOnly,
            ThreadId::new(),
            provider,
            SessionSource::Exec,
            "cache-comparison-test".to_owned(),
            None,
            false,
            None,
            None,
            HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        );
        model.use_responses_lite = lite;
        let mut setup = client.current_client_setup().await.unwrap();
        // No live credentials or endpoint access. Model an admitted managed scope.
        setup.auth = Some(CodexAuth::from_api_key("synthetic-key"));
        setup.auth_policy_epoch = Some(1);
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

        let before_projection = delivery_projection(None, lite);
        assert!(before_projection.get("prompt_cache_comparison_response_id").is_none());

        let mut first = request.clone();
        let completion = client.attach_cache_comparison(&setup, &model, &mut first);
        let first_delivery = delivery_projection(Some(&first), lite);
        assert_eq!(
            first_delivery.get("prompt_cache_comparison_response_id"),
            Some(&serde_json::Value::Null),
        );
        assert_eq!(completion.is_some(), supported, "{base_url}; lite={lite}");
        assert!(
            serde_json::to_value(&first)
                .unwrap()
                .get("prompt_cache_options")
                .is_none()
        );

        // Only an admitted sampling completion becomes the next baseline.
        let (tx_event, rx_event) = codex_api::response_event_channel::response_event_channel(2);
        tx_event
            .try_send(Ok(ResponseEvent::Created))
            .unwrap();
        tx_event
            .try_send(Ok(ResponseEvent::Completed {
                response_id: "resp_completed".to_owned(),
                token_usage: None,
                end_turn: None,
            }))
            .unwrap();
        drop(tx_event);
        let telemetry = SessionTelemetry::new(
            ThreadId::new(),
            &model.slug,
            &model.slug,
            None,
            None,
            None,
            "cache-comparison-test".to_owned(),
            false,
            "test".to_owned(),
            SessionSource::Exec,
        );
        let (mut stream, _) = map_response_stream(
            codex_api::ResponseStream {
                rx_event,
                upstream_request_id: None,
            },
            telemetry,
            client.state.provider.clone(),
            None,
            None,
            completion,
            /* retain_ancestry */ false,
        );
        assert!(matches!(stream.next().await, Some(Ok(ResponseEvent::Created))));
        assert!(matches!(
            stream.next().await,
            Some(Ok(ResponseEvent::Completed { .. }))
        ));
        let mut followup = request.clone();
        assert_eq!(
            client.attach_cache_comparison(&setup, &model, &mut followup).is_some(),
            supported,
        );
        let http = serde_json::to_value(&followup).unwrap();
        let ws = serde_json::to_value(ResponsesWsRequest::ResponseCreate(
            ResponseCreateWsRequest::from(&followup),
        ))
        .unwrap();
        let expected =
            supported.then(|| serde_json::json!({"comparison_response_id": "resp_completed"}));
        assert_eq!(http.get("prompt_cache_options"), expected.as_ref());
        assert_eq!(ws.get("prompt_cache_options"), expected.as_ref());
        let followup_delivery = delivery_projection(Some(&followup), lite);
        let expected_id = if supported {
            serde_json::json!("resp_completed")
        } else {
            serde_json::Value::Null
        };
        assert_eq!(
            followup_delivery.get("prompt_cache_comparison_response_id"),
            Some(&expected_id),
        );
        assert_eq!(followup.input, request.input);
        assert_eq!(followup.prompt_cache_key, request.prompt_cache_key);
        assert!(responses_request_properties_match(&request, &followup));

        setup.auth_policy_epoch = Some(2);
        let mut after_rollover = request.clone();
        assert_eq!(
            client.attach_cache_comparison(&setup, &model, &mut after_rollover).is_some(),
            supported,
        );
        assert!(after_rollover.prompt_cache_options.is_none());
        setup.auth_policy_epoch = None;
        assert!(
            client.attach_cache_comparison(&setup, &model, &mut after_rollover)
                .is_none()
        );
        setup.auth_policy_epoch = Some(1);
        let mut old_model = ModelInfo::from_public_model_id("gpt-5.5".into());
        old_model.use_responses_lite = lite;
        assert!(
            client.attach_cache_comparison(&setup, &old_model, &mut after_rollover)
                .is_none()
        );
    }
}
