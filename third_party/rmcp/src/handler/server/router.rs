use std::{
    borrow::Cow,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use prompt::{IntoPromptRoute, PromptRoute};
use tool::{IntoToolRoute, ToolRoute};

use super::{
    ServerHandler, common::reject_cursor, shape_result_for_protocol_version, validate_request_meta,
    validate_tool_task_response,
};
use crate::{
    RoleServer, Service,
    model::{
        ClientNotification, ClientRequest, ErrorCode, ListPromptsResult, ListToolsResult, ProtocolVersion,
        ServerCapabilities, ServerResult,
    },
    service::NotificationContext,
};

pub mod prompt;
pub mod tool;

#[non_exhaustive]
pub struct Router<S> {
    pub tool_router: tool::ToolRouter<S>,
    pub prompt_router: prompt::PromptRouter<S>,
    pub service: Arc<S>,
    peer_slot: Arc<std::sync::OnceLock<crate::service::Peer<RoleServer>>>,
    /// Whether the wrapped handler has ever returned a `next_cursor`.
    has_paginated: AtomicBool,
}

impl<S> Router<S>
where
    S: ServerHandler,
{
    pub fn new(service: S) -> Self {
        let (notifier, peer_slot) = tool::ToolRouter::<S>::deferred_peer_notifier();
        let mut tool_router = tool::ToolRouter::new();
        tool_router.set_notifier(notifier);
        Self {
            tool_router,
            prompt_router: prompt::PromptRouter::new(),
            service: Arc::new(service),
            peer_slot,
            has_paginated: AtomicBool::new(false),
        }
    }

    /// Accepts a client's cursor only if the wrapped handler could have issued
    /// it. A handler that ignores cursors would otherwise answer a second page
    /// that silently lacks the routed items.
    fn check_wrapped_cursor(
        &self,
        cursor_check: Result<(), crate::ErrorData>,
        paginated: bool,
    ) -> Result<(), crate::ErrorData> {
        if paginated {
            self.has_paginated.store(true, Ordering::Relaxed);
        }
        if self.has_paginated.load(Ordering::Relaxed) {
            return Ok(());
        }
        cursor_check
    }

    pub fn with_tool<R, A>(mut self, route: R) -> Self
    where
        R: IntoToolRoute<S, A>,
    {
        self.tool_router.add_route(route.into_tool_route());
        self
    }

    pub fn with_tools(mut self, routes: impl IntoIterator<Item = ToolRoute<S>>) -> Self {
        for route in routes {
            self.tool_router.add_route(route);
        }
        self
    }

    pub fn with_prompt<R, A: 'static>(mut self, route: R) -> Self
    where
        R: IntoPromptRoute<S, A>,
    {
        self.prompt_router.add_route(route.into_prompt_route());
        self
    }

    pub fn with_prompts(mut self, routes: impl IntoIterator<Item = PromptRoute<S>>) -> Self {
        for route in routes {
            self.prompt_router.add_route(route);
        }
        self
    }

    /// Adds the capabilities the router serves to `initialize` and `get_info`.
    ///
    /// `tools.listChanged` is forced on because the notifier installed by
    /// `Router::new` announces changes to the visible tool list.
    fn add_router_capabilities(&self, capabilities: &mut ServerCapabilities) {
        self.add_router_discover_capabilities(capabilities);
        capabilities
            .tools
            .get_or_insert_with(Default::default)
            .list_changed = Some(true);
    }

    /// Adds the capabilities the router serves to `server/discover`, keeping
    /// the wrapped handler's `listChanged` values.
    ///
    /// `tools` is declared even with no routes, matching what `get_info` has
    /// always reported. `prompts` is declared only when a route exists, so a
    /// handler without prompts does not start advertising them.
    fn add_router_discover_capabilities(&self, capabilities: &mut ServerCapabilities) {
        capabilities.tools.get_or_insert_with(Default::default);
        if !self.prompt_router.map.is_empty() {
            capabilities.prompts.get_or_insert_with(Default::default);
        }
    }
}

impl<S> Service<RoleServer> for Router<S>
where
    S: ServerHandler,
{
    async fn handle_notification(
        &self,
        notification: <RoleServer as crate::service::ServiceRole>::PeerNot,
        context: NotificationContext<RoleServer>,
    ) -> Result<(), crate::ErrorData> {
        if matches!(
            &notification,
            ClientNotification::InitializedNotification(_)
        ) {
            let _ = self.peer_slot.set(context.peer.clone());
        }
        self.service
            .handle_notification(notification, context)
            .await
    }
    async fn handle_request(
        &self,
        request: <RoleServer as crate::service::ServiceRole>::PeerReq,
        context: crate::service::RequestContext<RoleServer>,
    ) -> Result<<RoleServer as crate::service::ServiceRole>::Resp, crate::ErrorData> {
        let protocol_version = context.protocol_version();
        match request {
            ClientRequest::InitializeRequest(request) => self
                .service
                .handle_request(ClientRequest::InitializeRequest(request), context)
                .await
                .map(|mut result| {
                    if let ServerResult::InitializeResult(result) = &mut result {
                        self.add_router_capabilities(&mut result.capabilities);
                    }
                    result
                }),
            ClientRequest::DiscoverRequest(request) => self
                .service
                .handle_request(ClientRequest::DiscoverRequest(request), context)
                .await
                .map(|mut result| {
                    if let ServerResult::DiscoverResult(result) = &mut result {
                        self.add_router_discover_capabilities(&mut result.capabilities);
                    }
                    result
                }),
            ClientRequest::CallToolRequest(request) => {
                if self
                    .tool_router
                    .map
                    .contains_key(request.params.name.as_ref())
                    || !self.tool_router.transparent_when_not_found
                {
                    validate_request_meta(self, &context, false)?;
                    let client_declared_tasks = context
                        .client_capabilities()
                        .is_some_and(|caps| caps.supports_tasks());
                    let tool_call_context = crate::handler::server::tool::ToolCallContext::new(
                        self.service.as_ref(),
                        request.params,
                        context,
                    );
                    let result =
                        self.tool_router
                            .call(tool_call_context)
                            .await
                            .and_then(|response| {
                                validate_tool_task_response(&response, client_declared_tasks, || {
                                    ServerHandler::get_info(self.service.as_ref())
                                        .capabilities
                                        .supports_tasks()
                                })?;
                                Ok(ServerResult::from(response))
                            });
                    shape_result_for_protocol_version(result, protocol_version.as_ref())
                } else {
                    self.service
                        .handle_request(ClientRequest::CallToolRequest(request), context)
                        .await
                }
            }
            ClientRequest::ListToolsRequest(request) => {
                validate_request_meta(self, &context, false)?;
                if !self.tool_router.transparent_when_not_found {
                    reject_cursor(request.params.as_ref())?;
                    return shape_result_for_protocol_version(
                        Ok(ServerResult::ListToolsResult(ListToolsResult {
                            tools: self.tool_router.list_all(),
                            ..Default::default()
                        })),
                        protocol_version.as_ref(),
                    );
                }
                let cursor_check = reject_cursor(request.params.as_ref());
                let first_page = cursor_check.is_ok();
                let mut result = match self
                    .service
                    .handle_request(ClientRequest::ListToolsRequest(request), context)
                    .await
                {
                    Ok(ServerResult::ListToolsResult(result)) => {
                        self.check_wrapped_cursor(cursor_check, result.next_cursor.is_some())?;
                        result
                    }
                    Err(error) if error.code == ErrorCode::METHOD_NOT_FOUND => {
                        cursor_check?;
                        ListToolsResult::default()
                    }
                    other => return other,
                };
                result.tools.retain(|item| !self.tool_router.map.contains_key(item.name.as_ref()));
                if first_page {
                    result.tools.splice(0..0, self.tool_router.list_all());
                }
                shape_result_for_protocol_version(
                    Ok(ServerResult::ListToolsResult(result)),
                    protocol_version.as_ref(),
                )
            }
            ClientRequest::GetPromptRequest(request) => {
                if self.prompt_router.has_route(request.params.name.as_ref()) {
                    validate_request_meta(self, &context, false)?;
                    let prompt_context = crate::handler::server::prompt::PromptContext::from_request(
                        self.service.as_ref(),
                        request.params,
                        context,
                    );
                    let result = self
                        .prompt_router
                        .get_prompt(prompt_context)
                        .await
                        .map(ServerResult::from);
                    shape_result_for_protocol_version(result, protocol_version.as_ref())
                } else {
                    self.service
                        .handle_request(ClientRequest::GetPromptRequest(request), context)
                        .await
                }
            }
            ClientRequest::ListPromptsRequest(request) => {
                validate_request_meta(self, &context, false)?;
                let cursor_check = reject_cursor(request.params.as_ref());
                let first_page = cursor_check.is_ok();
                let mut result = match self
                    .service
                    .handle_request(ClientRequest::ListPromptsRequest(request), context)
                    .await
                {
                    Ok(ServerResult::ListPromptsResult(result)) => {
                        self.check_wrapped_cursor(cursor_check, result.next_cursor.is_some())?;
                        result
                    }
                    Err(error) if error.code == ErrorCode::METHOD_NOT_FOUND => {
                        cursor_check?;
                        ListPromptsResult::default()
                    }
                    other => return other,
                };
                result.prompts.retain(|item| !self.prompt_router.has_route(item.name.as_ref()));
                if first_page {
                    result.prompts.splice(0..0, self.prompt_router.list_all());
                }
                shape_result_for_protocol_version(
                    Ok(ServerResult::ListPromptsResult(result)),
                    protocol_version.as_ref(),
                )
            }
            rest => self.service.handle_request(rest, context).await,
        }
    }

    fn get_info(&self) -> <RoleServer as crate::service::ServiceRole>::Info {
        let mut info = ServerHandler::get_info(&self.service);
        self.add_router_capabilities(&mut info.capabilities);
        info
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        ServerHandler::supported_protocol_versions(&self.service)
    }
}
