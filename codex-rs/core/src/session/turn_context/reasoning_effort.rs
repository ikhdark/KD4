use super::*;

const WAITS_FOR_NEXT_TURN: &str =
    "The new reasoning effort applies from your next message: the work that runs now cannot change it without losing its cached context.";

/// A reasoning effort selected after the turn was built. A client can send the
/// composer's selection as a settings update right behind the turn start, so
/// the turn takes it directly until it prepares its first model request. A later
/// one waits for the next request, which appends it behind everything sent so far.
#[derive(Debug, Default)]
pub(crate) struct LateReasoningEffort(std::sync::Mutex<LateReasoningEffortState>);

#[derive(Debug, Default)]
struct LateReasoningEffortState {
    sampled: bool,
    selected: Option<Option<ReasoningEffortConfig>>,
    /// Selected after the first request and not part of one yet.
    next: Option<ReasoningEffortConfig>,
}

impl LateReasoningEffort {
    fn state(&self) -> std::sync::MutexGuard<'_, LateReasoningEffortState> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn selected(&self) -> Option<Option<ReasoningEffortConfig>> {
        self.state().selected.clone()
    }

    /// False once the turn has prepared a model request.
    fn select(&self, effort: Option<ReasoningEffortConfig>) -> bool {
        let mut state = self.state();
        if state.sampled {
            return false;
        }
        state.selected = Some(effort);
        true
    }

    fn select_for_next_request(&self, effort: Option<ReasoningEffortConfig>) {
        self.state().next = effort;
    }

    /// Everything that reads the effort from here on sees what the request at hand uses.
    fn begin_request(&self) {
        let mut state = self.state();
        state.sampled = true;
        if let Some(next) = state.next.take() {
            state.selected = Some(Some(next));
        }
    }
}
impl TurnContext {
    pub(crate) fn effective_reasoning_effort(&self) -> Option<ReasoningEffortConfig> {
        self.request_reasoning_effort()
    }

    pub(crate) fn effective_reasoning_effort_for_tracing(&self) -> String {
        self.effective_reasoning_effort()
            .map(|effort| effort.to_string())
            .unwrap_or_else(|| "default".to_string())
    }

    pub(crate) fn request_reasoning_effort(&self) -> Option<ReasoningEffortConfig> {
        crate::client::request_effort_for_model(
            &self.model_info,
            self.current_configured_reasoning_effort(),
        )
    }

    fn current_configured_reasoning_effort(&self) -> Option<ReasoningEffortConfig> {
        self.late_reasoning_effort
            .selected()
            .unwrap_or_else(|| self.configured_reasoning_effort.clone())
    }

    /// The effort this turn runs at: the one it was built with, or a later
    /// selection that one of its requests took.
    pub(crate) fn current_reasoning_effort(&self) -> Option<ReasoningEffortConfig> {
        self.late_reasoning_effort
            .selected()
            .unwrap_or_else(|| self.reasoning_effort.clone())
    }
}

impl Session {
    fn supports_effort_updates(turn: &TurnContext) -> bool {
        turn.model_info.supports_reasoning_effort_updates
            && !turn.session_source.is_non_root_agent()
    }

    /// A settings update selects the effort of a running turn when it keeps the turn's model. Before
    /// the first model request that holds for any effort. Later the change has to fit behind what
    /// was sent, which takes a model with positional updates. Otherwise it waits for the next turn,
    /// and the user is told.
    pub(crate) async fn select_reasoning_effort_for_running_turn(&self) {
        let turn = {
            let active_turn = self.active_turn.lock().await;
            active_turn
                .as_ref()
                .and_then(|active_turn| active_turn.task.as_ref())
                .filter(|task| task.kind == crate::state::TaskKind::Regular)
                .map(|task| Arc::clone(&task.turn_context))
        };
        let Some(turn) = turn else {
            return;
        };
        let selected = {
            let state = self.state.lock().await;
            let configuration = &state.session_configuration;
            (Some(configuration.model.as_str()) == turn.config.model.as_deref())
                .then(|| configuration.model_reasoning_effort.clone())
        };
        let Some(effort) = selected else {
            return;
        };
        if effort == turn.current_reasoning_effort() {
            // Also takes back a selection that no request has used yet.
            turn.late_reasoning_effort.select_for_next_request(None);
            return;
        }
        let applies_to_turn = turn.late_reasoning_effort.select(effort.clone())
            || self.can_append_effort(&turn, effort.as_ref()).await;
        if applies_to_turn {
            turn.late_reasoning_effort.select_for_next_request(effort.clone());
        }
        tracing::info!(
            target: "codex_task_observation",
            thread_id = %self.thread_id,
            turn_id = %turn.sub_id,
            effort = ?effort,
            applies_to_turn,
            "reasoning effort selected during a turn"
        );
        // A worker keeps the effort that it was given, whatever its settings say.
        if !applies_to_turn && !turn.session_source.is_non_root_agent() {
            self.send_event(&turn, EventMsg::Warning(WarningEvent { message: WAITS_FOR_NEXT_TURN.to_string() })).await;
        }
    }

    /// Whether the next request can switch to this effort and still begin with everything the last
    /// one sent, including its own effort.
    async fn can_append_effort(&self, turn: &TurnContext, effort: Option<&ReasoningEffortConfig>) -> bool {
        effort.is_some_and(|effort| {
            !matches!(effort, ReasoningEffortConfig::Custom(_))
                && turn.model_info.supported_reasoning_levels.iter().any(|level| level.effort == *effort)
        }) && self.pinned_request_reasoning_effort(turn).await.is_some()
    }
    /// Append rather than rewrite the prefix. A new pin takes its baseline from
    /// the current turn, never from replay/import or replaced history.
    pub(crate) async fn record_reasoning_effort_override(
        &self,
        turn: &TurnContext,
    ) -> CodexResult<()> {
        // The request at hand is built from the effort that is chosen now. Validate the
        // selected value, not just the pinned wire baseline, before persisting it.
        turn.late_reasoning_effort.begin_request();
        let selected = turn.request_reasoning_effort();
        crate::client::validate_request_effort_for_model(&turn.model_info, selected.as_ref())
            .map_err(CodexErr::InvalidRequest)?;
        let Some(selected) = selected.filter(|effort| {
            Self::supports_effort_updates(turn)
                && !matches!(effort, ReasoningEffortConfig::Custom(_))
        }) else {
            self.state.lock().await.reasoning_effort_pin = None;
            return Ok(());
        };
        let (baseline, history_version) = {
            let mut state = self.state.lock().await;
            let history_version = state.history.history_version();
            let baseline = match state.reasoning_effort_pin.as_ref() {
                Some((model, version, baseline, latest))
                    if model == &turn.model_info.slug
                        && *version == history_version
                        && turn.model_info.supported_reasoning_levels.iter()
                            .any(|level| &level.effort == baseline) =>
                {
                    if latest == &selected {
                        return Ok(());
                    }
                    baseline.clone()
                }
                _ => {
                    // The retained active-window suffix can already select
                    // this effort. Never adopt a historical baseline: the new
                    // pin is still derived entirely from the current turn.
                    let latest = state
                        .history
                        .raw_items()
                        .iter()
                        .rev()
                        .take_while(|item| !matches!(item, ResponseItem::Compaction { .. }))
                        .find_map(|item| match item {
                            ResponseItem::ConfigurationUpdate { reasoning } => Some(&reasoning.effort),
                            _ => None,
                        });
                    if latest == Some(&selected) {
                        state.reasoning_effort_pin = Some((
                            turn.model_info.slug.clone(),
                            history_version,
                            selected.clone(),
                            selected,
                        ));
                        return Ok(());
                    }
                    selected.clone()
                }
            };
            (baseline, history_version)
        };
        self.record_conversation_items(
            turn,
            &[ResponseItem::ConfigurationUpdate {
                reasoning: codex_protocol::models::ConfigurationReasoning {
                    effort: selected.clone(),
                },
            }],
        )
        .await?;
        self.state.lock().await.reasoning_effort_pin = Some((
            turn.model_info.slug.clone(),
            history_version,
            baseline,
            selected,
        ));
        Ok(())
    }

    /// Read the sampling baseline without changing the user's selected effort.
    pub(crate) async fn request_reasoning_effort(
        &self,
        turn: &TurnContext,
    ) -> Option<ReasoningEffortConfig> {
        self.pinned_request_reasoning_effort(turn)
            .await
            .or_else(|| turn.request_reasoning_effort())
    }

    async fn pinned_request_reasoning_effort(
        &self,
        turn: &TurnContext,
    ) -> Option<ReasoningEffortConfig> {
        if Self::supports_effort_updates(turn)
            && let state = self.state.lock().await
            && let Some((model, version, baseline, _)) = &state.reasoning_effort_pin
            && model == &turn.model_info.slug
            && *version == state.history.history_version()
            && turn.model_info.supported_reasoning_levels.iter()
                .any(|level| &level.effort == baseline)
        {
            return Some(baseline.clone());
        }
        None
    }

    /// Snapshot (selected effort, request-level effort) once for a compaction
    /// attempt. A turn can still receive an effort change before its next
    /// sample, but that must not change an already prepared compaction.
    pub(crate) async fn compaction_reasoning_efforts(
        &self,
        turn: &TurnContext,
    ) -> (Option<ReasoningEffortConfig>, Option<ReasoningEffortConfig>) {
        let selected = turn.request_reasoning_effort();
        // An absent or custom effort suppresses positional updates, as sampling does
        // after clearing the pin. Presets can reuse the sampling baseline.
        let request_effort = if matches!(selected.as_ref(), None | Some(ReasoningEffortConfig::Custom(_))) {
            selected.clone()
        } else {
            self.pinned_request_reasoning_effort(turn)
                .await
                .or_else(|| selected.clone())
        };
        (selected, request_effort)
    }

    /// Compaction can run before sampling records the selected effort
    /// (pre-sampling or manual compaction, or a resumed session whose effort
    /// changed). Return the update sampling would append, so the compaction
    /// samples at the selected effort without rewriting the cached prefix.
    pub(crate) fn compaction_reasoning_effort_update(
        turn: &TurnContext,
        input: &[ResponseItem],
        selected: Option<&ReasoningEffortConfig>,
        request_effort: Option<&ReasoningEffortConfig>,
    ) -> Option<ResponseItem> {
        let selected = selected.filter(|effort| {
            Self::supports_effort_updates(turn)
                && !matches!(effort, ReasoningEffortConfig::Custom(_))
        })?;
        let effective = input
            .iter()
            .rev()
            .find_map(|item| match item {
                ResponseItem::ConfigurationUpdate { reasoning } => Some(&reasoning.effort),
                _ => None,
            })
            .or(request_effort);
        if effective == Some(selected) {
            return None;
        }
        Some(ResponseItem::ConfigurationUpdate {
            reasoning: codex_protocol::models::ConfigurationReasoning {
                effort: selected.clone(),
            },
        })
    }
}
