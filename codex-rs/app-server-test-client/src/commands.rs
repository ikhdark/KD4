//! Dispatch of a command and the request sequence of each conversational command.

mod dynamic_tools_arg;
mod elicitation;
mod session;
mod telemetry;

use std::path::PathBuf;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use codex_app_server_protocol_types::DynamicToolSpec;
use codex_app_server_protocol_types::LoginAccountResponse;
use codex_app_server_protocol_types::ModelListParams;
use codex_app_server_protocol_types::ThreadListParams;
use codex_app_server_protocol_types::ThreadResumeParams;
use codex_app_server_protocol_types::ThreadStartParams;
use codex_app_server_protocol_types::TurnStartParams;
use codex_app_server_protocol_types::UserInput as V2UserInput;

use crate::Cli;
use crate::CliCommand;
use crate::Endpoint;
use crate::FiniteCommand;
use crate::process::serve;
use crate::resolve_endpoint;
use crate::resolve_shared_websocket_url;
use crate::until;
use dynamic_tools_arg::ensure_dynamic_tools_unused;
use dynamic_tools_arg::parse_dynamic_tools_arg;
use elicitation::thread_decrement_elicitation;
use elicitation::thread_hold_elicitation;
use elicitation::thread_increment_elicitation;
use session::with_client;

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
