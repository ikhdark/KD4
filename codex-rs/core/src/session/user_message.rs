//! Owns turning accepted user input into its history message.

use codex_protocol::models::LocalImagePreparation;

use crate::session::*;
use crate::session::item_events::BackgroundCommandAppendReceipt;

impl Session {
    pub(crate) async fn response_item_from_user_input(
        &self,
        input: Vec<UserInput>,
    ) -> std::io::Result<ResponseItem> {
        use codex_utils_image::MAX_PROMPT_IMAGE_SOURCE_BYTES;
        // Local images overlap their read and base64 conversion only while the
        // sources in flight together fit the single-file limit, so the raw
        // snapshots alive at once stay within what one maximum-size image
        // already needs. Each source is charged at its observed size before it
        // is read and until its conversion returns.
        const LOCAL_IMAGE_ACQUISITION_WINDOW: usize = 4;
        const SOURCE_BUDGET_UNIT_BYTES: u64 = 1024;
        let source_budget_units =
            (MAX_PROMPT_IMAGE_SOURCE_BYTES as u64).div_ceil(SOURCE_BUDGET_UNIT_BYTES) as u32;
        let source_budget = tokio::sync::Semaphore::new(source_budget_units as usize);
        let mut acquisitions = Vec::new();
        let mut image_index = 0;
        for item in &input {
            if matches!(item, UserInput::Image { .. } | UserInput::LocalImage { .. }) {
                image_index += 1;
            }
            if let UserInput::LocalImage { path, detail } = item {
                let source_budget = &source_budget;
                acquisitions.push(async move {
                    let acquired: std::io::Result<_> = async {
                        let absolute = codex_utils_absolute_path::AbsolutePathBuf::try_from(
                            std::path::absolute(path)?,
                        )
                        .map_err(std::io::Error::other)?;
                        let uri = codex_utils_path_uri::PathUri::from(absolute);
                        let fs = codex_exec_server::LOCAL_FS.as_ref();
                        let metadata = fs.get_metadata(&uri, None).await?;
                        codex_utils_image::validate_image_source(metadata.is_file, metadata.size)?;
                        let units = u32::try_from(metadata.size.div_ceil(SOURCE_BUDGET_UNIT_BYTES))
                            .unwrap_or(source_budget_units)
                            .clamp(1, source_budget_units);
                        let charge = source_budget
                            .acquire_many(units)
                            .await
                            .map_err(std::io::Error::other)?;
                        let bytes = fs
                            .read_file_bounded(&uri, metadata.size as usize, None)
                            .await?
                            .ok_or_else(|| {
                                std::io::Error::new(
                                    std::io::ErrorKind::InvalidData,
                                    "image source changed or exceeded its size limit",
                                )
                            })?;
                        Ok((bytes, charge))
                    }
                    .await;
                    let (acquired, charge) = acquired.map_err(|error| std::io::Error::new(error.kind(),
                        format!("Required image attachment {image_index} at {} could not be read: {error}", path.display())))?;
                    let path = path.clone();
                    let detail = detail.unwrap_or(codex_protocol::models::DEFAULT_IMAGE_DETAIL);
                    let content = tokio::task::spawn_blocking(move || {
                        codex_protocol::models::local_image_content_items_from_acquired_bytes(
                            &path,
                            Ok(acquired),
                            image_index,
                            detail,
                            LocalImagePreparation::Defer,
                        )
                    })
                    .await
                    .map_err(std::io::Error::other)?;
                    drop(charge);
                    Ok::<_, std::io::Error>(content)
                });
            }
        }
        // Results are taken in input order, so the first image that fails in
        // that order still decides the error, as when they were read one by one.
        let mut images = std::collections::VecDeque::new();
        {
            let mut acquired =
                futures::stream::iter(acquisitions).buffered(LOCAL_IMAGE_ACQUISITION_WINDOW);
            while let Some(content) = acquired.next().await {
                images.push_back(content?);
            }
        }
        let response_item = if images.is_empty() {
            ResponseItem::from(ResponseInputItem::from_user_input(
                input,
                LocalImagePreparation::Defer,
            ))
        } else {
        // Keep the original source/detail labels while assembling pure content.
        ResponseItem::from(
            ResponseInputItem::from_user_input_with_local_image_content(
                input,
                |path, index, detail| {
                    // The loop above acquires one snapshot per local image, in input
                    // order; render a missing one as that image's read failure.
                    images.pop_front().unwrap_or_else(|| {
                        codex_protocol::models::local_image_content_items_from_acquired_bytes(
                            path,
                            Err(std::io::Error::other("local image snapshot is unavailable")),
                            index,
                            detail,
                            LocalImagePreparation::Defer,
                        )
                    })
                },
            ),
        )
        };
        // A cold decode runs on the bounded blocking stage, not on this task.
        crate::image_preparation::prepare_required_user_images_async(response_item).await
    }
}

impl Session {
    pub(crate) async fn record_user_prompt_and_emit_turn_item(
        self: &Arc<Self>,
        turn_context: &Arc<TurnContext>,
        input: &[UserInput],
        mut response_item: ResponseItem,
        identity: UserInputIdentity,
        steering: bool,
    ) -> std::io::Result<()> {
        turn_context.turn_timing_state.record_user_input();
        let mut user_message_item = UserMessageItem::new(input);
        let suffix = identity
            .accepted_receipt()
            .map_or(user_message_item.id.as_str(), |receipt| {
                receipt.item_id_suffix.as_str()
            });
        let response_item_id = ResponseItemId::with_suffix(
            crate::event_mapping::USER_INPUT_ITEM_ID_BASE,
            suffix,
        );
        user_message_item.id = response_item_id.to_string();
        user_message_item.client_id = identity.client_id().map(str::to_owned);
        response_item.set_id(Some(response_item_id));
        // Persist the user message to history, but emit the turn item from `UserInput` so
        // UI-only `text_elements` are preserved. `ResponseItem::Message` does not carry
        // those spans, and `record_response_item_and_emit_turn_item` would drop them.
        // Recovered steering can arrive in the next turn's startup batch.
        // Its durable input receipt retains the original admission kind.
        let anchor_steering = steering || identity.is_receipted_steering();
        self.record_conversation_items_committed(
            turn_context, std::slice::from_ref(&response_item), false, (None, None), anchor_steering, None,
        ).await?;
        let turn_item = TurnItem::UserMessage(user_message_item);
        self.emit_turn_item_started(turn_context, &turn_item).await;
        let UserInputIdentity::Receipted(receipt) = identity else {
            self.emit_turn_item_completed(turn_context, turn_item).await;
            return Ok(());
        };
        // Preserve the only durable copy of UI spans until the completion
        // append, not merely the subsequent durability barrier, succeeded.
        let appended = std::sync::OnceLock::new();
        self.emit_turn_item_completed_inner(turn_context, turn_item, Some(&|result| {
            let _ = appended.set(result);
        })).await;
        if !matches!(appended.get(), Some(BackgroundCommandAppendReceipt::Accepted)) {
            tracing::warn!(target: "codex_core::session", "user item projection deferred to durable history reconciliation");
            // A canonical ID prevents cold recovery from sampling this prompt.
            if let Err(error) = self.live_thread().flush_durable().await {
                tracing::error!(target: "codex_core::session", %error, "could not confirm recorded input durability");
            }
            return Ok(());
        }
        if let Err(error) = self.complete_accepted_input_receipt(&receipt).await
        {
            // Canonical append has committed. Never return this prompt to
            // runnable recovery merely because receipt settlement failed.
            tracing::warn!(target: "codex_core::session", %error, "recorded input receipt settlement remains pending");
            let session = Arc::clone(self);
            let custody = self.retain_tool_dispatch_commit();
            tokio::spawn(async move {
                let _custody = custody;
                for delay in [100, 500, 1000] {
                    tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                    if session.complete_accepted_input_receipt(&receipt).await.is_ok() { return; }
                }
                // Cold recovery recognizes the deterministic recorded ID.
                tracing::error!(target: "codex_core::session", "input receipt settlement deferred to durable history reconciliation");
            });
        }
        // Keep the accepted input ordered in the rollout, then let the sampling or terminal
        // barrier materialize the complete prefix once. Materializing here would force an extra
        // disk transaction immediately before every initial model request.
        Ok(())
    }
}
