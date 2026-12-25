//! MCP elicitation request tracking and policy handling.
//!
//! RMCP clients call into this module when a server asks Codex to elicit data
//! from the user. It decides whether the request can be automatically accepted,
//! must be declined by policy, or should be surfaced as a Codex protocol event
//! and later resolved through the stored responder.

mod response_policy;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::Weak;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use crate::mcp::McpPermissionPromptAutoApproveContext;
use crate::mcp::mcp_permission_prompt_is_auto_approved;
use crate::rmcp_client::NoExternalSchemaRetrieval;
use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use async_channel::Sender;
use codex_protocol::approvals::ElicitationRequest;
use codex_protocol::approvals::ElicitationRequestEvent;
use codex_protocol::mcp::RequestId as ProtocolRequestId;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::schema_validation::check_input_schema;
use codex_rmcp_client::Elicitation;
use codex_rmcp_client::ElicitationResponse;
use codex_rmcp_client::SendElicitation;
use futures::future::FutureExt;
use rmcp::model::ElicitationAction;
use rmcp::model::RequestId;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tokio_util::sync::DropGuard;
pub(crate) use response_policy::elicitation_is_rejected_by_policy;
use response_policy::can_auto_accept_elicitation;
use response_policy::validate_form_response;

const UNSUPPORTED_FORM_SCHEMA: &str = "invalid or unsupported MCP elicitation form schema";
const METADATA_NOT_SERIALIZABLE: &str = "failed to serialize MCP elicitation metadata";

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

static NEXT_ELICITATION_REQUEST_ID: AtomicU64 = AtomicU64::new(0);
const ROUTED_REQUEST_ID_PREFIX: &str = "codex-mcp-elicitation-";

type StartupReply = futures::future::BoxFuture<'static, ElicitationResponse>;

/// Request-scoped initialization route. It does not publish an ordinary thread
/// or admit turns, and independent request futures cannot inherit each other's handler.
#[derive(Clone)]
pub struct StartupElicitationHandler {
    reply: Arc<
        dyn Fn(codex_protocol::ThreadId, ElicitationRequestEvent) -> StartupReply + Send + Sync,
    >,
}

#[derive(Clone)]
struct StartupElicitationScope {
    handler: StartupElicitationHandler,
    lifetime: CancellationToken,
}

tokio::task_local! {
    static STARTUP_ELICITATION_HANDLER: StartupElicitationScope;
}

impl StartupElicitationHandler {
    pub fn new<F>(
        reply: impl Fn(codex_protocol::ThreadId, ElicitationRequestEvent) -> F + Send + Sync + 'static,
    ) -> Self
    where
        F: std::future::Future<Output = ElicitationResponse> + Send + 'static,
    {
        Self {
            reply: Arc::new(move |thread_id, request| Box::pin(reply(thread_id, request))),
        }
    }

    pub async fn scope<F: std::future::Future>(&self, future: F) -> F::Output {
        let lifetime = CancellationToken::new();
        let _retire = lifetime.clone().drop_guard();
        STARTUP_ELICITATION_HANDLER
            .scope(StartupElicitationScope { handler: self.clone(), lifetime }, future)
            .await
    }

    /// Capture the caller's route before spawning its owned startup operation.
    /// The operation can finish cleanup after the caller is dropped, but cannot
    /// issue or keep waiting on a form after the originating RPC scope ends.
    pub fn inherit<F: std::future::Future>(future: F) -> impl std::future::Future<Output = F::Output> {
        let scope = STARTUP_ELICITATION_HANDLER.try_with(Clone::clone).ok();
        async move {
            match scope {
                Some(scope) => STARTUP_ELICITATION_HANDLER.scope(scope, future).await,
                None => future.await,
            }
        }
    }
}

type StartupOwner = (codex_protocol::ThreadId, StartupElicitationScope);

/// Keeps the startup handler live only while the owning startup operation runs.
pub struct StartupElicitationRoute {
    router: ElicitationRequestRouter,
    _owner: Option<Arc<StartupOwner>>,
}

impl StartupElicitationRoute {
    /// Pass this view only to the manager created by this startup operation.
    pub fn router(&self) -> ElicitationRequestRouter {
        self.router.clone()
    }
}

/// Holds an owner-provided registration while an MCP elicitation is waiting for a response.
#[derive(Clone)]
pub struct ElicitationLifecycle {
    register: Arc<dyn Fn() -> Box<dyn Send + Sync> + Send + Sync>,
}

impl ElicitationLifecycle {
    pub fn new<T>(register: impl Fn() -> T + Send + Sync + 'static) -> Self
    where
        T: Send + Sync + 'static,
    {
        Self {
            register: Arc::new(move || Box::new(register())),
        }
    }

    fn start(&self) -> ActiveElicitation {
        ActiveElicitation {
            _registration: (self.register)(),
        }
    }
}

struct ActiveElicitation {
    _registration: Box<dyn Send + Sync>,
}

/// Routes model-visible elicitation response tokens to their exact pending responders.
///
/// One router is shared by every MCP runtime created for a thread. The public response token is
/// generated by Codex rather than copied from the MCP connection, so separate runtimes may reuse
/// the same server request ID without colliding.
#[derive(Clone, Default)]
pub struct ElicitationRequestRouter {
    requests: Arc<StdMutex<ResponderMap>>,
    startup: Option<Weak<StartupOwner>>,
}

struct PendingElicitationRequest {
    router: ElicitationRequestRouter,
    key: (String, RequestId),
    _lifetime: DropGuard,
}

impl Drop for PendingElicitationRequest {
    fn drop(&mut self) {
        self.router
            .requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.key);
    }
}

impl ElicitationRequestRouter {
    /// Create a manager-specific route, retired when its operation finishes or is cancelled.
    /// Ordinary response tokens continue to share the same responder map.
    pub fn startup_route(&self, thread_id: codex_protocol::ThreadId) -> StartupElicitationRoute {
        let owner = STARTUP_ELICITATION_HANDLER
            .try_with(|scope| Arc::new((thread_id, scope.clone())))
            .ok();
        StartupElicitationRoute {
            router: Self {
                requests: Arc::clone(&self.requests),
                startup: owner.as_ref().map(Arc::downgrade),
            },
            _owner: owner,
        }
    }

    /// Track router-owned prompts until their MCP callback is dropped. A
    /// queued event may reach the UI after cancellation removed the responder.
    pub fn request_lifetime(
        &self,
        server_name: &str,
        request_id: &ProtocolRequestId,
    ) -> Option<CancellationToken> {
        let ProtocolRequestId::String(id) = request_id else {
            return None;
        };
        if !id.starts_with(ROUTED_REQUEST_ID_PREFIX) {
            return None;
        }
        let key = (server_name.to_owned(), RequestId::String(id.clone().into()));
        let lifetime = self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .map(|(_, lifetime)| lifetime.clone())
            .unwrap_or_else(|| {
                let lifetime = CancellationToken::new();
                lifetime.cancel();
                lifetime
            });
        Some(lifetime)
    }

    async fn resolve(
        &self,
        server_name: String,
        id: RequestId,
        response: ElicitationResponse,
    ) -> Result<()> {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&(server_name, id))
            .ok_or_else(|| anyhow!("elicitation request not found"))?
            .0
            .send(response)
            .map_err(elicitation_response_undelivered)
    }
}

#[derive(Clone)]
pub(crate) struct ElicitationRequestManager {
    router: ElicitationRequestRouter,
    pub(crate) approval_policy: Arc<StdMutex<AskForApproval>>,
    pub(crate) permission_profile: Arc<StdMutex<PermissionProfile>>,
    auto_deny: Arc<StdMutex<bool>>,
    lifecycle: Option<ElicitationLifecycle>,
}

impl ElicitationRequestManager {
    pub(crate) fn new(
        approval_policy: AskForApproval,
        permission_profile: PermissionProfile,
        lifecycle: Option<ElicitationLifecycle>,
        router: ElicitationRequestRouter,
    ) -> Self {
        Self {
            router,
            approval_policy: Arc::new(StdMutex::new(approval_policy)),
            permission_profile: Arc::new(StdMutex::new(permission_profile)),
            auto_deny: Arc::new(StdMutex::new(false)),
            lifecycle,
        }
    }

    pub(crate) fn auto_deny(&self) -> bool {
        self.auto_deny
            .lock()
            .map(|auto_deny| *auto_deny)
            .unwrap_or(false)
    }

    pub(crate) fn set_auto_deny(&self, auto_deny: bool) {
        if let Ok(mut current) = self.auto_deny.lock() {
            *current = auto_deny;
        }
    }

    pub(crate) async fn resolve(
        &self,
        server_name: String,
        id: RequestId,
        response: ElicitationResponse,
    ) -> Result<()> {
        self.router.resolve(server_name, id, response).await
    }

    pub(crate) fn router(&self) -> ElicitationRequestRouter {
        ElicitationRequestRouter {
            requests: Arc::clone(&self.router.requests),
            startup: None,
        }
    }

    /// Reuse the policy state and ordinary responder map without inheriting the
    /// previous startup operation's handler.
    pub(crate) fn for_startup(&self, router: &ElicitationRequestRouter) -> Self {
        let mut requests = self.clone();
        requests.router.startup.clone_from(&router.startup);
        requests
    }

    pub(crate) fn make_sender(
        &self,
        server_name: String,
        tx_event: Sender<Event>,
    ) -> SendElicitation {
        let router = self.router.clone();
        let approval_policy = self.approval_policy.clone();
        let permission_profile = self.permission_profile.clone();
        let auto_deny = self.auto_deny.clone();
        let lifecycle = self.lifecycle.clone();
        Box::new(move |_id, elicitation| {
            let router = router.clone();
            let tx_event = tx_event.clone();
            let server_name = server_name.clone();
            let approval_policy = approval_policy.clone();
            let permission_profile = permission_profile.clone();
            let auto_deny = auto_deny.clone();
            let lifecycle = lifecycle.clone();
            async move {
                let auto_deny = auto_deny
                    .lock()
                    .map(|auto_deny| *auto_deny)
                    .unwrap_or(false);
                if auto_deny {
                    return Ok(ElicitationResponse {
                        action: ElicitationAction::Decline,
                        content: None,
                        meta: None,
                    });
                }

                let approval_policy = approval_policy
                    .lock()
                    .map(|policy| *policy)
                    .unwrap_or(AskForApproval::Never);
                let permission_profile = permission_profile
                    .lock()
                    .map(|profile| profile.clone())
                    .unwrap_or_default();
                let auto_accept = mcp_permission_prompt_is_auto_approved(
                    approval_policy,
                    &permission_profile,
                    McpPermissionPromptAutoApproveContext::default(),
                ) && can_auto_accept_elicitation(&elicitation);
                if !auto_accept && elicitation_is_rejected_by_policy(approval_policy) {
                    return Ok(ElicitationResponse {
                        action: ElicitationAction::Decline,
                        content: None,
                        meta: None,
                    });
                }

                let request = match elicitation {
                    Elicitation::Mcp(rmcp::model::ElicitRequestParams::FormElicitationParams {
                        meta,
                        message,
                        requested_schema,
                    }) => {
                        let requested_schema = serde_json::to_value(requested_schema)
                            .context("failed to serialize MCP elicitation schema")?;
                        check_input_schema(&requested_schema)
                            .context(UNSUPPORTED_FORM_SCHEMA)?;
                        if auto_accept {
                            return Ok(ElicitationResponse {
                                action: ElicitationAction::Accept,
                                content: Some(serde_json::json!({})),
                                meta: None,
                            });
                        }
                        ElicitationRequest::Form {
                            meta: meta
                                .map(serde_json::to_value)
                                .transpose()
                                .context(METADATA_NOT_SERIALIZABLE)?,
                            message,
                            requested_schema,
                        }
                    }
                    Elicitation::Mcp(rmcp::model::ElicitRequestParams::UrlElicitationParams {
                        meta,
                        message,
                        url,
                        elicitation_id,
                    }) => ElicitationRequest::Url {
                        meta: meta
                            .map(serde_json::to_value)
                            .transpose()
                            .context(METADATA_NOT_SERIALIZABLE)?,
                        message,
                        url,
                        elicitation_id,
                    },
                    // Codex cannot present an elicitation mode it does not know.
                    Elicitation::Mcp(_) => {
                        return Ok(ElicitationResponse {
                            action: ElicitationAction::Decline,
                            content: None,
                            meta: None,
                        });
                    }
                    Elicitation::OpenAiForm {
                        meta,
                        message,
                        requested_schema,
                    } => ElicitationRequest::OpenAiForm {
                        meta,
                        message,
                        requested_schema,
                    },
                };
                let form_validator = match &request {
                    ElicitationRequest::Form { requested_schema, .. } => Some(
                        jsonschema::options()
                            .should_validate_formats(true)
                            .with_retriever(NoExternalSchemaRetrieval)
                            .build(requested_schema)
                            .map_err(|_| anyhow!(UNSUPPORTED_FORM_SCHEMA))?,
                    ),
                    ElicitationRequest::Url { .. } | ElicitationRequest::OpenAiForm { .. } => None,
                };
                let public_request_id = format!(
                    "{ROUTED_REQUEST_ID_PREFIX}{}",
                    NEXT_ELICITATION_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
                );
                let routed_request_id = RequestId::String(public_request_id.clone().into());
                let _active_elicitation = lifecycle.as_ref().map(ElicitationLifecycle::start);
                let event = ElicitationRequestEvent {
                    turn_id: None,
                    server_name: server_name.clone(),
                    id: ProtocolRequestId::String(public_request_id),
                    request,
                };
                let startup = router
                    .startup
                    .as_ref()
                    .and_then(Weak::upgrade)
                    .map(|owner| owner.as_ref().clone());
                if let Some((thread_id, scope)) = startup {
                    let response = tokio::select! {
                        biased;
                        () = scope.lifetime.cancelled() => ElicitationResponse {
                            action: ElicitationAction::Cancel,
                            content: None,
                            meta: None,
                        },
                        response = async { (scope.handler.reply)(thread_id, event).await } => response,
                    };
                    return Ok(validate_form_response(form_validator.as_ref(), response));
                }
                let (tx, rx) = oneshot::channel();
                let lifetime = CancellationToken::new();
                let pending_request = PendingElicitationRequest {
                    router: router.clone(),
                    key: (server_name.clone(), routed_request_id),
                    _lifetime: lifetime.clone().drop_guard(),
                };
                {
                    let mut lock = router
                        .requests
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    lock.insert(pending_request.key.clone(), (tx, lifetime));
                }
                crate::event_queue::send_event(
                    &tx_event,
                    Event {
                        id: "mcp_elicitation_request".to_string(),
                        msg: EventMsg::ElicitationRequest(event),
                    },
                )
                .await
                .context("failed to deliver elicitation request")?;
                let response = rx
                    .await
                    .context("elicitation request channel closed unexpectedly")?;
                Ok(validate_form_response(form_validator.as_ref(), response))
            }
            .boxed()
        })
    }
}

type ResponderMap =
    HashMap<(String, RequestId), (oneshot::Sender<ElicitationResponse>, CancellationToken)>;

/// The waiter for this elicitation is gone, so its response reached nobody.
pub fn elicitation_response_undelivered(response: impl std::fmt::Debug) -> anyhow::Error {
    anyhow!("failed to send elicitation response: {response:?}")
}
