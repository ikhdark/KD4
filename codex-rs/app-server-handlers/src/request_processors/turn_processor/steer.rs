//! Owns adding input to a running turn.

use codex_protocol::protocol::AdditionalContextEntry as CoreAdditionalContextEntry;
use indexmap::IndexMap;

use super::TurnRequestProcessor;
use super::input::map_additional_context;
use super::input::validate_user_input_image_urls;
use super::super::AnalyticsJsonRpcError;
use super::super::ClientResponsePayload;
use super::super::CodexErrorInfo;
use super::super::CodexThread;
use super::super::ConnectionRequestId;
use super::super::CoreInputItem;
use super::super::InputError;
use super::super::JSONRPCErrorError;
use super::super::Result;
use super::super::SteerInputError;
use super::super::TurnError;
use super::super::TurnSteerParams;
use super::super::TurnSteerRequestError;
use super::super::TurnSteerResponse;
use super::super::V2UserInput;
use super::super::internal_error;
use super::super::invalid_request;

fn steer_input_error(err: SteerInputError) -> (JSONRPCErrorError, Option<AnalyticsJsonRpcError>) {
    let (message, data, error_type) = match err {
        SteerInputError::ReceiptUnavailable { message } => return (internal_error(message), None),
        SteerInputError::IdempotencyConflict => return (
            invalid_request("clientUserMessageId was already used with different steering contents"), None,
        ),
        SteerInputError::AdditionalContextUnavailable { message } => {
            return (internal_error(message), None);
        }
        SteerInputError::NoActiveTurn(_) => (
            "no active turn to steer".to_string(),
            Some(serde_json::json!({"reason": "noActiveTurn"})),
            Some(AnalyticsJsonRpcError::TurnSteer(
                TurnSteerRequestError::NoActiveTurn,
            )),
        ),
        SteerInputError::ExpectedTurnMismatch { expected, actual } => (
            format!("expected active turn id `{expected}` but found `{actual}`"),
            Some(serde_json::json!({
                "reason": "expectedTurnMismatch",
                "expectedTurnId": expected,
                "actualTurnId": actual,
            })),
            Some(AnalyticsJsonRpcError::TurnSteer(
                TurnSteerRequestError::ExpectedTurnMismatch,
            )),
        ),
        SteerInputError::ActiveTurnNotSteerable { turn_kind } => {
            let (message, turn_steer_error) = match turn_kind {
                codex_protocol::protocol::NonSteerableTurnKind::Review => (
                    "cannot steer a review turn".to_string(),
                    TurnSteerRequestError::NonSteerableReview,
                ),
                codex_protocol::protocol::NonSteerableTurnKind::Compact => (
                    "cannot steer a compact turn".to_string(),
                    TurnSteerRequestError::NonSteerableCompact,
                ),
            };
            let error = TurnError {
                message: message.clone(),
                codex_error_info: Some(CodexErrorInfo::ActiveTurnNotSteerable {
                    turn_kind: turn_kind.into(),
                }),
                additional_details: None,
            };
            let data = match serde_json::to_value(error) {
                Ok(data) => Some(data),
                Err(error) => {
                    tracing::error!(
                        target: super::LOG_TARGET, ?error,
                        "failed to serialize active-turn-not-steerable turn error"
                    );
                    None
                }
            };
            (
                message,
                data,
                Some(AnalyticsJsonRpcError::TurnSteer(turn_steer_error)),
            )
        }
        SteerInputError::EmptyInput => (
            "input must not be empty".to_string(),
            Some(serde_json::json!({"reason": "emptyInput"})),
            Some(AnalyticsJsonRpcError::Input(InputError::Empty)),
        ),
        SteerInputError::PendingInputLimitExceeded {
            max_items,
            max_bytes,
        } => (
            format!(
                "pending input limit exceeded (maximum {max_items} items or {max_bytes} bytes)"
            ),
            Some(serde_json::json!({
                "reason": "pendingInputLimitExceeded",
                "maxItems": max_items,
                "maxBytes": max_bytes,
            })),
            None,
        ),
    };
    let mut error = invalid_request(message);
    error.data = data;
    (error, error_type)
}

impl TurnRequestProcessor {
    pub(crate) async fn turn_steer(
        &self,
        request_id: &ConnectionRequestId,
        mut params: TurnSteerParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        validate_user_input_image_urls(&params.input).inspect_err(|_| {
            self.track_error_response(request_id, /*error_type*/ None);
        })?;
        let additional_context = map_additional_context(params.additional_context.take())
            .inspect_err(|_| {
                self.track_error_response(request_id, /*error_type*/ None);
            })?;
        self.turn_steer_inner(request_id, params, additional_context)
            .await
            .map(|response| Some(response.into()))
    }

    pub(in crate::request_processors) fn steer_receipt_fingerprint(params: &TurnSteerParams) -> Result<String, JSONRPCErrorError> {
        let items: Vec<_> = params.input.iter().cloned().map(V2UserInput::into_core).collect();
        let context = map_additional_context(params.additional_context.clone())?;
        CodexThread::steer_input_fingerprint(&items, &context, &params.responsesapi_client_metadata)
            .map_err(|error| internal_error(error.to_string()))
    }

    async fn turn_steer_inner(
        &self,
        request_id: &ConnectionRequestId,
        params: TurnSteerParams,
        additional_context: IndexMap<String, CoreAdditionalContextEntry>,
    ) -> Result<TurnSteerResponse, JSONRPCErrorError> {
        let (_, thread) = self
            .load_direct_input_thread(&params.thread_id)
            .await
            .inspect_err(|_| {
                self.track_error_response(request_id, /*error_type*/ None);
            })?;

        if params.expected_turn_id.is_empty() {
            self.track_error_response(request_id, /*error_type*/ None);
            return Err(invalid_request("expectedTurnId must not be empty"));
        }
        self.outgoing
            .record_request_turn_id(request_id, &params.expected_turn_id)
            .await;
        if let Err(error) = Self::validate_v2_input_limit(&params.input) {
            self.track_error_response(
                request_id,
                Some(AnalyticsJsonRpcError::Input(InputError::TooLarge)),
            );
            return Err(error);
        }

        let mapped_items: Vec<CoreInputItem> = params
            .input
            .into_iter()
            .map(V2UserInput::into_core)
            .collect();
        let result = match (params.queued_submission_id, params.client_user_message_id) {
            (Some(submission_id), None) => thread.steer_unkeyed_queue_input(
                mapped_items,
                additional_context,
                &params.expected_turn_id,
                &submission_id,
                params.responsesapi_client_metadata,
            ).await,
            (_, client_id) => thread.steer_input(
                mapped_items,
                additional_context,
                Some(&params.expected_turn_id),
                client_id,
                params.responsesapi_client_metadata,
            ).await,
        };
        let turn_id = result.map_err(|err| {
            let (error, error_type) = steer_input_error(err);
            self.track_error_response(request_id, error_type);
            error
        })?;
        Ok(TurnSteerResponse { turn_id })
    }
}
