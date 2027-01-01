use super::auth::RemoteControlConnectionAuth;
use super::auth::load_remote_control_auth;
use super::auth::recover_remote_control_auth;
use super::diagnostic_remote_control_url;
use super::enroll::format_headers;
use super::protocol::normalize_remote_control_base_url;
use http::HeaderMap;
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

/// Pages are followed here so that no client has to loop.
const CLIENT_LIST_PAGE_SIZE: u32 = 100;
const CLIENT_LIST_MAX_PAGES: usize = 50;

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
        cursor: Option<&'a str>,
        order: Option<RemoteControlClientsListOrder>,
    },
    Revoke {
        url: &'a Url,
    },
}

struct ClientManagementResponse {
    account_id: String,
    status: http::StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
    retry_at: Option<OffsetDateTime>,
}

pub(super) async fn list_remote_control_clients_with_pool(
    http_clients: &RouteAwareClientPool,
    request_state: &super::RemoteControlEnrollmentState,
    remote_control_url: &str,
    auth_manager: &Arc<AuthManager>,
    params: &RemoteControlClientsListParams,
) -> io::Result<RemoteControlClientsListResponse> {
    let environment_id = match params.environment_id.as_deref().filter(|id| !id.is_empty()) {
        Some(environment_id) => environment_id.to_string(),
        None => request_state
            .snapshot()
            .map(|enrollment| enrollment.environment_id)
            .ok_or_else(|| {
                io::Error::new(
                    ErrorKind::InvalidInput,
                    "remote control has no enrolled environment yet; enable remote control first",
                )
            })?,
    };
    let url = environment_clients_url(remote_control_url, &environment_id)?;
    let client = http_clients
        .client_for_url(url.as_str())
        .await
        .map_err(|error| io::Error::other(error.without_url()))?;
    let mut data = Vec::<RemoteControlClient>::new();
    let mut listed_account: Option<String> = None;
    let mut next_cursor = params.cursor.clone();
    for _ in 0..CLIENT_LIST_MAX_PAGES {
        let (account_id, page) = request_client_page(
            &client,
            request_state,
            auth_manager,
            &url,
            next_cursor.as_deref(),
            params.order,
        )
        .await?;
        // A cursor belongs to one account; never mix the devices of two.
        if listed_account.get_or_insert_with(|| account_id.clone()) != &account_id {
            return Err(io::Error::new(
                ErrorKind::WouldBlock,
                super::POLICY_IDENTITY_CHANGED,
            ));
        }
        data.extend(page.items.into_iter().map(RemoteControlClient::from));
        let previous = std::mem::replace(&mut next_cursor, page.cursor);
        if next_cursor.is_none() {
            break;
        }
        if next_cursor == previous {
            return Err(io::Error::other(
                "remote control client list returned the same page cursor twice",
            ));
        }
    }
    // The service can lag a live connection. Only supplement matching rows
    // for this authenticated account and environment, keeping server order.
    let selected = request_state.enrollment.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(enrollment) = selected.as_ref()
        && Some(&enrollment.account_id) == listed_account.as_ref()
        && enrollment.environment_id == environment_id
    {
        request_state.client_activity().merge(&mut data);
    }
    Ok(RemoteControlClientsListResponse { data, next_cursor })
}

async fn request_client_page(
    client: &RouteAwareClientPool,
    request_state: &super::RemoteControlEnrollmentState,
    auth_manager: &Arc<AuthManager>,
    url: &Url,
    cursor: Option<&str>,
    order: Option<RemoteControlClientsListOrder>,
) -> io::Result<(String, ListRemoteControlClientsResponse)> {
    let ClientManagementResponse {
        account_id,
        status,
        headers,
        body,
        retry_at,
    } = send_client_management_request(
        client,
        request_state,
        auth_manager,
        ClientManagementRequest::List { url, cursor, order },
        "list remote control clients",
    )
    .await?;
    ensure_success_response(status, &headers, url, body.len(), retry_at, "client list")?;
    let page = serde_json::from_slice::<ListRemoteControlClientsResponse>(&body).map_err(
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
    Ok((account_id, page))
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
    let response = send_client_management_request(
        &client,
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
    let mut retries = 1..super::auth::REMOTE_CONTROL_AUTH_ATTEMPTS;
    loop {
        let auth = load_remote_control_auth(auth_manager).await?;
        let response =
            send_client_management_request_once(client, request_state, &auth, &request, action).await?;
        if response.status.as_u16() != 401
            || retries.next().is_none()
            || !recover_remote_control_auth(&mut auth_recovery, &mut auth_change_rx, &auth).await
        {
            return Ok(response);
        }
    }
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
        ClientManagementRequest::List { url, cursor, order } => {
            let mut query = vec![("limit", CLIENT_LIST_PAGE_SIZE.to_string())];
            if let Some(cursor) = cursor {
                query.push(("cursor", cursor.to_string()));
            }
            if let Some(order) = order {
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
    status: http::StatusCode,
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

impl From<RemoteControlClientResponse> for RemoteControlClient {
    fn from(client: RemoteControlClientResponse) -> Self {
        Self {
            client_id: client.client_id,
            display_name: client.display_name,
            device_type: client.device_type,
            platform: client.platform,
            os_version: client.os_version,
            device_model: client.device_model,
            app_version: client.app_version,
            // An unreadable date is an unknown date. It must not hide the
            // list, the only place from which a device can be revoked.
            last_seen_at: client
                .last_seen_at
                .and_then(|at| OffsetDateTime::parse(&at, &Rfc3339).ok())
                .map(OffsetDateTime::unix_timestamp),
        }
    }
}