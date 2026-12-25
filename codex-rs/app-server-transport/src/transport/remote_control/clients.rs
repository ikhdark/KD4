use super::auth::RemoteControlConnectionAuth;
use super::auth::load_remote_control_auth;
use super::auth::recover_remote_control_auth;
use super::diagnostic_remote_control_url;
use super::enroll::format_headers;
use super::protocol::normalize_remote_control_base_url;
use axum::http::HeaderMap;
use codex_app_server_protocol_types::RemoteControlClient;
use codex_app_server_protocol_types::RemoteControlClientsListOrder;
use codex_app_server_protocol_types::RemoteControlClientsListParams;
use codex_app_server_protocol_types::RemoteControlClientsListResponse;
use codex_app_server_protocol_types::RemoteControlClientsRevokeParams;
use codex_app_server_protocol_types::RemoteControlClientsRevokeResponse;
use codex_http_client::RouteAwareClientPool;
use codex_login::AuthManager;
use serde::Deserialize;
use std::io;
use std::io::ErrorKind;
use std::sync::Arc;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use url::Url;

const URL_CANNOT_BE_BASE: &str = "remote control URL cannot be a base";

const REMOTE_CONTROL_CLIENT_MANAGEMENT_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(30);

#[derive(Debug, Deserialize)]
struct ListRemoteControlClientsResponse {
    items: Vec<RemoteControlClientResponse>,
    #[serde(default)]
    cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RemoteControlClientResponse {
    client_id: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    device_type: Option<String>,
    #[serde(default)]
    platform: Option<String>,
    #[serde(default)]
    os_version: Option<String>,
    #[serde(default)]
    device_model: Option<String>,
    #[serde(default)]
    app_version: Option<String>,
    #[serde(default)]
    last_seen_at: Option<String>,
}

enum ClientManagementRequest<'a> {
    List {
        url: &'a Url,
        params: &'a RemoteControlClientsListParams,
    },
    Revoke {
        url: &'a Url,
    },
}

struct ClientManagementResponse {
    account_id: String,
    status: axum::http::StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
    retry_at: Option<OffsetDateTime>,
}


pub(super) async fn list_remote_control_clients_with_client(
    client: &RouteAwareClientPool,
    request_state: &super::RemoteControlEnrollmentState,
    remote_control_url: &str,
    auth_manager: &Arc<AuthManager>,
    params: RemoteControlClientsListParams,
) -> io::Result<RemoteControlClientsListResponse> {
    validate_client_list_params(&params)?;
    let url = environment_clients_url(remote_control_url, &params.environment_id)?;
    let response = send_client_management_request(
        client,
        request_state,
        auth_manager,
        ClientManagementRequest::List {
            url: &url,
            params: &params,
        },
        "list remote control clients",
    )
    .await?;
    let ClientManagementResponse {
        account_id,
        status,
        headers,
        body,
        retry_at,
    } = response;
    ensure_success_response(status, &headers, &url, body.len(), retry_at, "client list")?;
    let response = serde_json::from_slice::<ListRemoteControlClientsResponse>(&body).map_err(
        |err| {
            let err = super::enroll::format_remote_control_decode_error(&err);
            io::Error::other(format!(
                "failed to parse remote control client list response from `{}`: HTTP {status}, {}, body bytes: {}, decode error: {err}",
                diagnostic_remote_control_url(url.as_str()),
                format_headers(&headers),
                body.len()
            ))
        },
    )?;
    let mut data = response
        .items
        .into_iter()
        .map(RemoteControlClient::try_from)
        .collect::<io::Result<Vec<_>>>()?;
    // The service can lag a live connection. Only supplement matching rows
    // for this authenticated account and environment, keeping server order.
    let selected = request_state.enrollment.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(enrollment) = selected.as_ref()
        && enrollment.account_id == account_id
        && enrollment.environment_id == params.environment_id
    {
        request_state.client_activity().merge(&mut data);
    }
    Ok(RemoteControlClientsListResponse {
        data,
        next_cursor: response.cursor,
    })
}

pub(super) async fn list_remote_control_clients_with_pool(
    http_clients: &RouteAwareClientPool,
    request_state: &super::RemoteControlEnrollmentState,
    remote_control_url: &str,
    auth_manager: &Arc<AuthManager>,
    params: RemoteControlClientsListParams,
) -> io::Result<RemoteControlClientsListResponse> {
    validate_client_list_params(&params)?;
    let url = environment_clients_url(remote_control_url, &params.environment_id)?;
    let client = http_clients
        .client_for_url(url.as_str())
        .await
        .map_err(|error| io::Error::other(error.without_url()))?;
    list_remote_control_clients_with_client(
        &client, request_state, remote_control_url, auth_manager, params,
    )
    .await
}

fn validate_client_list_params(params: &RemoteControlClientsListParams) -> io::Result<()> {
    if params.environment_id.is_empty() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "remote control client list requires environmentId",
        ));
    }
    if params
        .limit
        .is_some_and(|limit| !(1..=100).contains(&limit))
    {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "remote control client list limit must be between 1 and 100",
        ));
    }
    Ok(())
}


pub(super) async fn revoke_remote_control_client_with_client(
    client: &RouteAwareClientPool,
    request_state: &super::RemoteControlEnrollmentState,
    remote_control_url: &str,
    auth_manager: &Arc<AuthManager>,
    params: RemoteControlClientsRevokeParams,
) -> io::Result<RemoteControlClientsRevokeResponse> {
    validate_client_revoke_params(&params)?;
    let mut url = environment_clients_url(remote_control_url, &params.environment_id)?;
    url.path_segments_mut()
        .map_err(|()| {
            io::Error::new(
                ErrorKind::InvalidInput,
                URL_CANNOT_BE_BASE,
            )
        })?
        .push(&params.client_id);
    let response = send_client_management_request(
        client,
        request_state,
        auth_manager,
        ClientManagementRequest::Revoke { url: &url },
        "revoke remote control client",
    )
    .await?;
    let ClientManagementResponse {
        status,
        headers,
        body,
        retry_at,
        ..
    } = response;
    ensure_success_response(status, &headers, &url, body.len(), retry_at, "client revoke")?;
    Ok(RemoteControlClientsRevokeResponse {})
}

pub(super) async fn revoke_remote_control_client_with_pool(
    http_clients: &RouteAwareClientPool,
    request_state: &super::RemoteControlEnrollmentState,
    remote_control_url: &str,
    auth_manager: &Arc<AuthManager>,
    params: RemoteControlClientsRevokeParams,
) -> io::Result<RemoteControlClientsRevokeResponse> {
    validate_client_revoke_params(&params)?;
    let mut url = environment_clients_url(remote_control_url, &params.environment_id)?;
    url.path_segments_mut()
        .map_err(|()| {
            io::Error::new(
                ErrorKind::InvalidInput,
                URL_CANNOT_BE_BASE,
            )
        })?
        .push(&params.client_id);
    let client = http_clients
        .client_for_url(url.as_str())
        .await
        .map_err(|error| io::Error::other(error.without_url()))?;
    revoke_remote_control_client_with_client(
        &client, request_state, remote_control_url, auth_manager, params,
    )
    .await
}

fn validate_client_revoke_params(params: &RemoteControlClientsRevokeParams) -> io::Result<()> {
    if params.environment_id.is_empty() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "remote control client revoke requires environmentId",
        ));
    }
    if params.client_id.is_empty() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "remote control client revoke requires clientId",
        ));
    }
    Ok(())
}

async fn send_client_management_request(
    client: &RouteAwareClientPool,
    request_state: &super::RemoteControlEnrollmentState,
    auth_manager: &Arc<AuthManager>,
    request: ClientManagementRequest<'_>,
    action: &str,
) -> io::Result<ClientManagementResponse> {
    let mut auth_recovery = auth_manager.unauthorized_recovery();
    let mut auth_change_rx = auth_manager.auth_change_receiver();
    for attempt in 0..super::auth::REMOTE_CONTROL_AUTH_ATTEMPTS {
        let auth = load_remote_control_auth(auth_manager).await?;
        let response =
            send_client_management_request_once(client, request_state, &auth, &request, action).await?;
        if response.status.as_u16() != 401
            || attempt + 1 == super::auth::REMOTE_CONTROL_AUTH_ATTEMPTS
            || !recover_remote_control_auth(&mut auth_recovery, &mut auth_change_rx, &auth).await
        {
            return Ok(response);
        }
    }
    unreachable!("bounded auth attempts always return the last response")
}

async fn send_client_management_request_once(
    client: &RouteAwareClientPool,
    request_state: &super::RemoteControlEnrollmentState,
    auth: &RemoteControlConnectionAuth,
    request: &ClientManagementRequest<'_>,
    action: &str,
) -> io::Result<ClientManagementResponse> {
    let auth_headers = auth.request_headers()?;
    let needs_success_body = matches!(request, ClientManagementRequest::List { .. });
    let request = match request {
        ClientManagementRequest::List { url, params } => {
            let mut query = Vec::new();
            if let Some(cursor) = &params.cursor {
                query.push(("cursor", cursor.clone()));
            }
            if let Some(limit) = params.limit {
                query.push(("limit", limit.to_string()));
            }
            if let Some(order) = params.order {
                query.push((
                    "order",
                    match order {
                        RemoteControlClientsListOrder::Asc => "asc",
                        RemoteControlClientsListOrder::Desc => "desc",
                    }
                    .to_string(),
                ));
            }
            client.get((*url).clone()).query(&query)
        }
        ClientManagementRequest::Revoke { url } => client.delete((*url).clone()),
    };
    request_state.admit_request()?;
    let request = request
        .timeout(REMOTE_CONTROL_CLIENT_MANAGEMENT_TIMEOUT)
        .headers(auth_headers);
    let response = auth
        .dispatch_request(request.send())
        .await?
        .map_err(|_| io::Error::other(format!("failed to {action} before a response was received")))?;
    let headers = response.headers().clone();
    let status = response.status();
    let retry_at = request_state.record_retry_after(status, &headers);
    // A successful DELETE has no response fields to consume.
    let body = if status.is_success() && !needs_success_body {
        Vec::new()
    } else {
        super::enroll::read_remote_control_response_body_for_status(response)
            .await
            .map_err(|_| io::Error::other(format!("failed to read {action} response")))?
    };
    Ok(ClientManagementResponse {
        account_id: auth.account_id.clone(),
        status,
        headers,
        body,
        retry_at,
    })
}

fn ensure_success_response(
    status: axum::http::StatusCode,
    headers: &HeaderMap,
    url: &Url,
    body_len: usize,
    retry_at: Option<OffsetDateTime>,
    response_kind: &str,
) -> io::Result<()> {
    if status.is_success() {
        return Ok(());
    }
    let diagnostic = format!(
        "remote control {response_kind} failed at `{}`: HTTP {status}, {}, body bytes: {body_len}",
        diagnostic_remote_control_url(url.as_str()),
        format_headers(headers)
    );
    if super::server_api::is_retryable_service_status(status) {
        return Err(super::RemoteControlServiceDeferred::from_response(retry_at, diagnostic));
    }
    let error_kind = match status.as_u16() {
        400 => ErrorKind::InvalidInput,
        401 | 403 => ErrorKind::PermissionDenied,
        404 => ErrorKind::NotFound,
        _ => ErrorKind::Other,
    };
    Err(io::Error::new(error_kind, diagnostic))
}

fn environment_clients_url(remote_control_url: &str, environment_id: &str) -> io::Result<Url> {
    let mut url = normalize_remote_control_base_url(remote_control_url)?
        .join("wham/remote/control/environments")
        .map_err(io::Error::other)?;
    url.path_segments_mut()
        .map_err(|()| {
            io::Error::new(
                ErrorKind::InvalidInput,
                URL_CANNOT_BE_BASE,
            )
        })?
        .push(environment_id)
        .push("clients");
    Ok(url)
}

impl TryFrom<RemoteControlClientResponse> for RemoteControlClient {
    type Error = io::Error;

    fn try_from(client: RemoteControlClientResponse) -> Result<Self, Self::Error> {
        Ok(Self {
            client_id: client.client_id,
            display_name: client.display_name,
            device_type: client.device_type,
            platform: client.platform,
            os_version: client.os_version,
            device_model: client.device_model,
            app_version: client.app_version,
            last_seen_at: client
                .last_seen_at
                .map(|last_seen_at| {
                    OffsetDateTime::parse(&last_seen_at, &Rfc3339)
                        .map(OffsetDateTime::unix_timestamp)
                        .map_err(|err| {
                            io::Error::new(
                                ErrorKind::InvalidData,
                                format!(
                                    "failed to parse remote control client last_seen_at `{last_seen_at}`: {err}"
                                ),
                            )
                        })
                })
                .transpose()?,
        })
    }
}
