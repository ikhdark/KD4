use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use codex_app_server_protocol_types::DynamicToolSpec;
use codex_app_server_protocol_types::LoginAccountResponse;
use codex_app_server_protocol_types::ModelListParams;
use codex_app_server_protocol_types::ThreadDecrementElicitationParams;
use codex_app_server_protocol_types::ThreadIncrementElicitationParams;
use codex_app_server_protocol_types::ThreadListParams;
use codex_app_server_protocol_types::ThreadResumeParams;
use codex_app_server_protocol_types::ThreadStartParams;
use codex_app_server_protocol_types::TurnStartParams;
use codex_app_server_protocol_types::UserInput as V2UserInput;
use codex_core::config::Config;
use codex_otel::OtelProvider;
use codex_otel::current_span_w3c_trace_context;
use codex_protocol::dynamic_tools::normalize_dynamic_tool_specs;
use codex_protocol::protocol::W3cTraceContext;
use codex_utils_cli::CliConfigOverrides;
use serde_json::Value;
use tracing::info_span;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::Cli;
use crate::CliCommand;
use crate::Endpoint;
use crate::FINITE_CLEANUP_TIMEOUT;
use crate::FiniteCommand;
use crate::client::CodexClient;
use crate::native_io::CommandOutput;
use crate::process::serve;
use crate::resolve_endpoint;
use crate::resolve_shared_websocket_url;
use crate::until;

const DEFAULT_ANALYTICS_ENABLED: bool = true;
const OTEL_SERVICE_NAME: &str = "codex-app-server-test-client";
const TRACE_DISABLED_MESSAGE: &str =
    "Not enabled - enable tracing in $CODEX_HOME/config.toml to get a trace URL!";

pub(super) async fn run_command(cli: Cli, budget: Option<FiniteCommand>) -> Result<()> {
    let deadline = budget.as_ref().map(|budget| budget.deadline);
    anyhow::ensure!(
        deadline.is_none_or(|deadline| Instant::now() < deadline),
        "finite command deadline expired before setup"
    );
    let Cli {
        codex_bin,
        url,
        config_overrides,
        dynamic_tools,
        command,
        ..
    } = cli;

    let resolve_endpoint = |codex_bin, url| {
        let endpoint = resolve_endpoint(codex_bin, url)?;
        Ok::<_, anyhow::Error>(match &budget {
            Some(budget) => Endpoint::Budgeted(Box::new(endpoint), budget.clone()),
            None => endpoint,
        })
    };

    match command {
        CliCommand::Serve { listen, kill } => {
            ensure_dynamic_tools_unused(&dynamic_tools, "serve")?;
            let codex_bin = codex_bin.unwrap_or_else(|| PathBuf::from("codex"));
            serve(&codex_bin, &config_overrides, &listen, kill)
        }
        CliCommand::SendMessage { user_message } => {
            ensure_dynamic_tools_unused(&dynamic_tools, "send-message")?;
            let endpoint = resolve_endpoint(codex_bin, url)?;
            send_message(&endpoint, &config_overrides, user_message).await
        }
        CliCommand::SendMessageV2 {
            experimental_api,
            user_message,
        } => {
            let endpoint = resolve_endpoint(codex_bin, url)?;
            send_message_v2_endpoint(
                &endpoint,
                &config_overrides,
                user_message,
                experimental_api,
                &dynamic_tools,
            )
            .await
        }
        CliCommand::ResumeMessageV2 {
            thread_id,
            user_message,
        } => {
            ensure_dynamic_tools_unused(&dynamic_tools, "resume-message-v2")?;
            let endpoint = resolve_endpoint(codex_bin, url)?;
            resume_message_v2(&endpoint, &config_overrides, thread_id, user_message).await
        }
        CliCommand::ThreadResume { thread_id } => {
            ensure_dynamic_tools_unused(&dynamic_tools, "thread-resume")?;
            let endpoint = resolve_endpoint(codex_bin, url)?;
            thread_resume_follow(&endpoint, &config_overrides, thread_id).await
        }
        CliCommand::Watch => {
            ensure_dynamic_tools_unused(&dynamic_tools, "watch")?;
            let endpoint = resolve_endpoint(codex_bin, url)?;
            watch(&endpoint, &config_overrides).await
        }
        CliCommand::TestLogin { device_code } => {
            ensure_dynamic_tools_unused(&dynamic_tools, "test-login")?;
            let endpoint = resolve_endpoint(codex_bin, url)?;
            test_login(&endpoint, &config_overrides, device_code).await
        }
        CliCommand::GetAccountRateLimits => {
            ensure_dynamic_tools_unused(&dynamic_tools, "get-account-rate-limits")?;
            let endpoint = resolve_endpoint(codex_bin, url)?;
            get_account_rate_limits(&endpoint, &config_overrides).await
        }
        CliCommand::ModelList => {
            ensure_dynamic_tools_unused(&dynamic_tools, "model-list")?;
            let endpoint = resolve_endpoint(codex_bin, url)?;
            model_list(&endpoint, &config_overrides).await
        }
        CliCommand::ThreadList { limit } => {
            ensure_dynamic_tools_unused(&dynamic_tools, "thread-list")?;
            let endpoint = resolve_endpoint(codex_bin, url)?;
            thread_list(&endpoint, &config_overrides, limit).await
        }
        CliCommand::ThreadIncrementElicitation { thread_id } => {
            ensure_dynamic_tools_unused(&dynamic_tools, "thread-increment-elicitation")?;
            let url = resolve_shared_websocket_url(codex_bin, url, "thread-increment-elicitation")?;
            thread_increment_elicitation(&url, thread_id)
        }
        CliCommand::ThreadDecrementElicitation {
            thread_id,
            lease_id,
        } => {
            ensure_dynamic_tools_unused(&dynamic_tools, "thread-decrement-elicitation")?;
            let url = resolve_shared_websocket_url(codex_bin, url, "thread-decrement-elicitation")?;
            thread_decrement_elicitation(&url, thread_id, lease_id)
        }
        CliCommand::ThreadHoldElicitation {
            thread_id,
            hold_seconds,
        } => {
            ensure_dynamic_tools_unused(&dynamic_tools, "thread-hold-elicitation")?;
            let url = resolve_shared_websocket_url(codex_bin, url, "thread-hold-elicitation")?;
            thread_hold_elicitation(&url, thread_id, hold_seconds)
        }
    }
}

struct SendMessagePolicies<'a> {
    command_name: &'static str,
    experimental_api: bool,
    dynamic_tools: &'a Option<Vec<DynamicToolSpec>>,
}

async fn send_message(
    endpoint: &Endpoint,
    config_overrides: &[String],
    user_message: String,
) -> Result<()> {
    let dynamic_tools = None;
    send_message_v2_with_policies(
        endpoint,
        config_overrides,
        user_message,
        SendMessagePolicies {
            command_name: "send-message",
            experimental_api: false,
            dynamic_tools: &dynamic_tools,
        },
    )
    .await
}

async fn send_message_v2_endpoint(
    endpoint: &Endpoint,
    config_overrides: &[String],
    user_message: String,
    experimental_api: bool,
    dynamic_tools_arg: &Option<String>,
) -> Result<()> {
    if dynamic_tools_arg.is_some() && !experimental_api {
        bail!("--dynamic-tools requires --experimental-api for send-message-v2");
    }
    let dynamic_tools = until(endpoint.deadline(), parse_dynamic_tools_arg(dynamic_tools_arg))
        .await
        .context("load dynamic tools within the finite command budget")?;

    send_message_v2_with_policies(
        endpoint,
        config_overrides,
        user_message,
        SendMessagePolicies {
            command_name: "send-message-v2",
            experimental_api,
            dynamic_tools: &dynamic_tools,
        },
    )
    .await
}

async fn resume_message_v2(
    endpoint: &Endpoint,
    config_overrides: &[String],
    thread_id: String,
    user_message: String,
) -> Result<()> {
    with_client("resume-message-v2", endpoint, config_overrides, |client| {
        let initialize = client.initialize()?;
        client.output.line(format_args!("< initialize response: {initialize:?}"))?;

        let resume_response = client.thread_resume(ThreadResumeParams {
            thread_id,
            ..Default::default()
        })?;
        client.output.line(format_args!("< thread/resume: {}", resume_response.thread.id))?;

        let turn_response = client.turn_start(TurnStartParams {
            thread_id: resume_response.thread.id.clone(),
            client_user_message_id: None,
            input: vec![V2UserInput::Text {
                text: user_message,
                text_elements: Vec::new(),
            }],
            ..Default::default()
        })?;
        client.output.line(format_args!("< turn/start: {}", turn_response.turn.id))?;

        client.stream_turn(&resume_response.thread.id, &turn_response.turn.id)?;

        Ok(())
    })
    .await
}

async fn thread_resume_follow(
    endpoint: &Endpoint,
    config_overrides: &[String],
    thread_id: String,
) -> Result<()> {
    with_client("thread-resume", endpoint, config_overrides, |client| {
        client.observe_only = true;
        let initialize = client.initialize()?;
        client.output.line(format_args!("< initialize response: {initialize:?}"))?;

        let resume_response = client.thread_resume(ThreadResumeParams {
            thread_id,
            ..Default::default()
        })?;
        client.output.line(format_args!("< thread/resume: {}", resume_response.thread.id))?;
        client.output.line(format_args!("< streaming notifications until process is terminated"))?;

        client.stream_notifications_forever()
    })
    .await
}

async fn watch(endpoint: &Endpoint, config_overrides: &[String]) -> Result<()> {
    with_client("watch", endpoint, config_overrides, |client| {
        client.observe_only = true;
        client.wire_dump = true;
        let initialize = client.initialize_with_notifications(true, &[])?;
        client.output.line(format_args!("< initialize response: {initialize:?}"))?;
        client.output.line(format_args!("< streaming inbound messages until process is terminated"))?;

        client.stream_notifications_forever()
    })
    .await
}

async fn send_message_v2_with_policies(
    endpoint: &Endpoint,
    config_overrides: &[String],
    user_message: String,
    policies: SendMessagePolicies<'_>,
) -> Result<()> {
    with_client(
        policies.command_name,
        endpoint,
        config_overrides,
        |client| {
            let initialize = client.initialize_with_experimental_api(policies.experimental_api)?;
            client.output.line(format_args!("< initialize response: {initialize:?}"))?;

            let thread_response = client.thread_start(ThreadStartParams {
                dynamic_tools: policies.dynamic_tools.clone(),
                ..Default::default()
            })?;
            client.output.line(format_args!("< thread/start: {}", thread_response.thread.id))?;
            let turn_params = TurnStartParams {
                thread_id: thread_response.thread.id.clone(),
                client_user_message_id: None,
                input: vec![V2UserInput::Text {
                    text: user_message,
                    // Test client sends plain text without UI element ranges.
                    text_elements: Vec::new(),
                }],
                ..Default::default()
            };

            let turn_response = client.turn_start(turn_params)?;
            client.output.line(format_args!("< turn/start: {}", turn_response.turn.id))?;

            client.stream_turn(&thread_response.thread.id, &turn_response.turn.id)?;

            Ok(())
        },
    )
    .await
}

async fn test_login(
    endpoint: &Endpoint,
    config_overrides: &[String],
    device_code: bool,
) -> Result<()> {
    with_client("test-login", endpoint, config_overrides, |client| {
        let initialize = client.initialize()?;
        client.output.line(format_args!("< initialize response: {initialize:?}"))?;

        let login_response = if device_code {
            client.login_account_chatgpt_device_code()?
        } else {
            client.login_account_chatgpt()?
        };
        client.output.line(format_args!("< account/login/start response: {login_response:?}"))?;
        let login_id = match login_response {
            LoginAccountResponse::Chatgpt { login_id, auth_url } => {
                client.output.line(format_args!("Open the following URL in your browser to continue:\n{auth_url}"))?;
                login_id
            }
            LoginAccountResponse::ChatgptDeviceCode {
                login_id,
                verification_url,
                user_code,
            } => {
                client.output.line(format_args!(
                    "Open the following URL and enter the code to continue:\n{verification_url}\n\nCode: {user_code}"
                ))?;
                login_id
            }
        };

        let completion = client.wait_for_account_login_completion(&login_id)?;
        client.output.line(format_args!("< account/login/completed notification: {completion:?}"))?;

        if completion.success {
            client.output.line(format_args!("Login succeeded."))?;
            Ok(())
        } else {
            bail!(
                "login failed: {}",
                completion
                    .error
                    .as_deref()
                    .unwrap_or("unknown error from account/login/completed")
            );
        }
    })
    .await
}

async fn get_account_rate_limits(endpoint: &Endpoint, config_overrides: &[String]) -> Result<()> {
    with_client(
        "get-account-rate-limits",
        endpoint,
        config_overrides,
        |client| {
            let initialize = client.initialize()?;
            client.output.line(format_args!("< initialize response: {initialize:?}"))?;

            let response = client.get_account_rate_limits()?;
            client.output.line(format_args!("< account/rateLimits/read response: {response:?}"))?;

            Ok(())
        },
    )
    .await
}

async fn model_list(endpoint: &Endpoint, config_overrides: &[String]) -> Result<()> {
    with_client("model-list", endpoint, config_overrides, |client| {
        let initialize = client.initialize()?;
        client.output.line(format_args!("< initialize response: {initialize:?}"))?;

        let response = client.model_list(ModelListParams::default())?;
        client.output.line(format_args!("< model/list response: {response:?}"))?;

        Ok(())
    })
    .await
}

async fn thread_list(endpoint: &Endpoint, config_overrides: &[String], limit: u32) -> Result<()> {
    with_client("thread-list", endpoint, config_overrides, |client| {
        let initialize = client.initialize()?;
        client.output.line(format_args!("< initialize response: {initialize:?}"))?;

        let response = client.thread_list(ThreadListParams {
            project_id: None,
            cursor: None,
            limit: Some(limit),
            sort_key: None,
            sort_direction: None,
            source_kinds: None,
            archived: None,
            parent_thread_id: None,
            ancestor_thread_id: None,
            cwd: None,
            search_term: None,
        })?;
        client.output.line(format_args!("< thread/list response: {response:?}"))?;

        Ok(())
    })
    .await
}

async fn with_client<T>(
    command_name: &'static str,
    endpoint: &Endpoint,
    config_overrides: &[String],
    f: impl FnOnce(&mut CodexClient) -> Result<T>,
) -> Result<T> {
    let deadline = endpoint.deadline();
    let tracing = until(deadline, TestClientTracing::initialize(config_overrides))
        .await
        .context("initialize command configuration and telemetry")?;
    let command_span = info_span!(
        target: crate::TRACE_TARGET,
        "app_server_test_client.command",
        otel.kind = "client",
        otel.name = command_name,
        app_server_test_client.command = command_name,
    );
    let trace_summary = command_span.in_scope(|| TraceSummary::capture(tracing.traces_enabled));
    let output = CommandOutput::new(deadline);
    let mut client = None;
    let result = command_span.in_scope(|| {
        let mut connected = CodexClient::connect(endpoint, config_overrides)?;
        connected.output = output.clone();
        let client = client.insert(connected);
        match deadline {
            Some(deadline) => client.with_operation_deadline(deadline, f)
                .context("finite command failed; remote turn cancellation was not confirmed and it may still be running; do not automatically resubmit"),
            None => f(client),
        }
    });
    // A successful operation and its required stdout are settled before any
    // transport or telemetry teardown can consume time.
    let displayed = output.finish();
    let settled = result.is_ok() && displayed.is_ok();
    let cleanup_deadline = match endpoint {
        Endpoint::Budgeted(_, budget) => {
            if settled {
                budget.confirm();
            }
            Some((Instant::now() + FINITE_CLEANUP_TIMEOUT).min(budget.cleanup_limit()))
        }
        _ if !settled => Some(Instant::now() + FINITE_CLEANUP_TIMEOUT),
        _ => None,
    };
    if let Some(client) = &mut client {
        client.shutdown_deadline = cleanup_deadline;
    }
    drop(client);
    let diagnostic_output = output.with_deadline(cleanup_deadline);
    let diagnostics = print_trace_summary(&diagnostic_output, &trace_summary)
        .and_then(|()| diagnostic_output.finish());
    drop(command_span);
    if let Some(otel) = tracing.otel_provider {
        // Telemetry must not turn an already settled finite operation into a timeout.
        match until(cleanup_deadline, async { Ok(otel.shutdown().await) }).await {
            Ok(report) if !report.is_complete() => {
                tracing::warn!(target: "otel_shutdown", ?report, "OpenTelemetry shutdown incomplete");
            }
            Err(_) => {
                tracing::warn!(target: "otel_shutdown", "OpenTelemetry shutdown not confirmed by command deadline");
            }
            Ok(_) => {}
        }
    }
    // Don't obscure the operation error with an additional display failure.
    let value = result?;
    displayed?;
    if deadline.is_some() {
        if let Err(error) = diagnostics {
            tracing::warn!(target: crate::TRACE_TARGET, %error, "finite command diagnostic output incomplete");
        }
    } else {
        diagnostics?;
    }
    Ok(value)
}

fn thread_increment_elicitation(url: &str, thread_id: String) -> Result<()> {
    let endpoint = Endpoint::ConnectWs(url.to_string());
    let mut client = CodexClient::connect(&endpoint, &[])?;

    let initialize = client.initialize()?;
    println!("< initialize response: {initialize:?}");

    let response = client.thread_increment_elicitation(ThreadIncrementElicitationParams {
        thread_id,
        hold_dispatch: false,
    })?;
    println!("< thread/incrementElicitation response: {response:?}");

    Ok(())
}

fn thread_decrement_elicitation(url: &str, thread_id: String, lease_id: String) -> Result<()> {
    let endpoint = Endpoint::ConnectWs(url.to_string());
    let mut client = CodexClient::connect(&endpoint, &[])?;

    let initialize = client.initialize()?;
    println!("< initialize response: {initialize:?}");

    let response = client.thread_decrement_elicitation(ThreadDecrementElicitationParams {
        thread_id,
        lease_id,
    })?;
    println!("< thread/decrementElicitation response: {response:?}");

    Ok(())
}

fn thread_hold_elicitation(url: &str, thread_id: String, hold_seconds: u64) -> Result<()> {
    let endpoint = Endpoint::ConnectWs(url.to_string());
    let mut client = CodexClient::connect(&endpoint, &[])?;
    client.observe_only = true;

    let initialize = client.initialize()?;
    println!("< initialize response: {initialize:?}");
    let hold_duration = Duration::from_secs(hold_seconds);
    // Check before acquiring a lease that could not be held as requested.
    Instant::now()
        .checked_add(hold_duration)
        .context("hold duration is too large")?;
    let response = client.thread_increment_elicitation(ThreadIncrementElicitationParams {
        thread_id: thread_id.clone(),
        hold_dispatch: false,
    })?;
    println!("< thread/incrementElicitation response: {response:?}");
    client.service_lease_connection(hold_duration)?;
    let response = client.thread_decrement_elicitation(ThreadDecrementElicitationParams {
        thread_id,
        lease_id: response.lease_id,
    })?;
    println!("< thread/decrementElicitation response: {response:?}");
    Ok(())
}

fn ensure_dynamic_tools_unused(dynamic_tools: &Option<String>, command: &str) -> Result<()> {
    if dynamic_tools.is_some() {
        bail!(
            "dynamic tools are only supported for v2 thread/start; remove --dynamic-tools for {command} or use send-message-v2"
        );
    }
    Ok(())
}

async fn parse_dynamic_tools_arg(dynamic_tools: &Option<String>) -> Result<Option<Vec<DynamicToolSpec>>> {
    let Some(raw_arg) = dynamic_tools.as_deref() else {
        return Ok(None);
    };

    let raw_json = if let Some(path) = raw_arg.strip_prefix('@') {
        tokio::fs::read_to_string(Path::new(path))
            .await
            .with_context(|| format!("read dynamic tools file {path}"))?
    } else {
        raw_arg.to_string()
    };

    let value: Value = serde_json::from_str(&raw_json).context("parse dynamic tools JSON")?;
    let values = match value {
        Value::Array(values) => values,
        Value::Object(_) => vec![value],
        _ => bail!("dynamic tools JSON must be an object or array"),
    };
    let tools = normalize_dynamic_tool_specs(values).context("decode dynamic tools")?;

    Ok(Some(tools))
}

struct TestClientTracing {
    otel_provider: Option<OtelProvider>,
    traces_enabled: bool,
}

impl TestClientTracing {
    async fn initialize(config_overrides: &[String]) -> Result<Self> {
        let cli_kv_overrides = CliConfigOverrides {
            raw_overrides: config_overrides.to_vec(),
        }
        .parse_overrides()
        .map_err(|e| anyhow::anyhow!("error parsing -c overrides: {e}"))?;
        let config = Config::load_with_cli_overrides(cli_kv_overrides)
            .await
            .context("error loading config")?;
        let otel_provider = codex_core::otel_init::build_provider_async(
            &config,
            env!("CARGO_PKG_VERSION"),
            Some(OTEL_SERVICE_NAME),
            DEFAULT_ANALYTICS_ENABLED,
        )
        .await
        .map_err(|e| anyhow::anyhow!("error loading otel config: {e}"))?;
        let traces_enabled = otel_provider
            .as_ref()
            .and_then(|provider| provider.tracer_provider.as_ref())
            .is_some();
        if let Some(provider) = otel_provider.as_ref()
            && traces_enabled
            && let Err(error) = tracing_subscriber::registry()
                .with(provider.tracing_layer())
                .try_init()
            && error.subscriber_installed()
        {
            tracing::warn!(target: crate::TRACE_TARGET, %error, "tracing is active without the log bridge");
        }
        Ok(Self {
            traces_enabled,
            otel_provider,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TraceSummary {
    Enabled { url: String },
    Disabled,
}

impl TraceSummary {
    fn capture(traces_enabled: bool) -> Self {
        if !traces_enabled {
            return Self::Disabled;
        }
        current_span_w3c_trace_context()
            .as_ref()
            .and_then(trace_url_from_context)
            .map_or(Self::Disabled, |url| Self::Enabled { url })
    }
}

fn trace_url_from_context(trace: &W3cTraceContext) -> Option<String> {
    let traceparent = trace.traceparent.as_deref()?;
    let mut parts = traceparent.split('-');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(_version), Some(trace_id), Some(_span_id), Some(_trace_flags))
            if trace_id.len() == 32 =>
        {
            Some(format!("go/trace/{trace_id}"))
        }
        _ => None,
    }
}

fn print_trace_summary(output: &CommandOutput, trace_summary: &TraceSummary) -> Result<()> {
    match trace_summary {
        TraceSummary::Enabled { url } => output.write(format_args!("\n[Datadog trace]\n{url}\n\n")),
        TraceSummary::Disabled => output.write(format_args!("\n[Datadog trace]\n{TRACE_DISABLED_MESSAGE}\n\n")),
    }
}
