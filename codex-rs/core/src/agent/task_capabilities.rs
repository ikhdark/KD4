use serde::Serialize;

const EDIT_NOT_AUTHORIZED: &str = "the assignment does not authorize that edit.";
const NO_PERMITTED_ROUTE: &str =
    "this assignment has no permitted route to that work, so the report may not establish it.";
const REFUSAL_FOLLOWED_BY_WORK: &str =
    "permitted work followed, but the report may not cover the refused operation.";
const NO_PERMITTED_WORK: &str =
    "and no permitted work followed, so the report may not establish the assignment.";
const EDIT_TARGETS_OMITTED: &str =
    "Additional edit targets were refused; target details exceeded the reporting limit.";
const WORK_TARGETS_OMITTED: &str =
    "Additional operation targets were refused and no permitted work followed; target details exceeded the reporting limit.";
const FOLLOWED_TARGETS_OMITTED: &str =
    "Additional operation targets were refused; permitted work followed, but target details exceeded the reporting limit.";
const CAPABILITY_REFUSAL_DISPOSITION: &str =
    "host_capability_refusal; not independent task acceptance";
const UNBOUND_WRITE_REFUSAL: &str =
    "unbound subagents are read-only; delegated source edits require a root-admitted typed writable assignment";
const READ_ONLY_WRITE_REFUSAL: &str = "read-only assignments cannot write source";
const DELEGATION_REFUSAL: &str =
    "workers cannot delegate execution authority; only the root can admit a new assignment";
const GATE_REFUSAL: &str =
    "workers cannot seal acceptance gates; the root must independently review their receipts";
const CONTRACT_REFUSAL: &str =
    "subagents cannot create or broaden execution contracts; work outside this contract requires root admission";
const EXTERNAL_TOOL_REFUSAL: &str =
    "this external/IO tool cannot enforce the worker's write contract; integration remains root-owned";

/// Coarse capability class used before dispatching a typed-agent tool call.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TypedToolClass {
    AgentCommunication,
    OwnTask,
    RootTaskControl,
    ReadSearch,
    CodeModeControl,
    Shell,
    StructuredEdit,
    DynamicExternal,
    Unknown,
}

impl TypedToolClass {
    /// Static catalog eligibility, not an execution grant. Assignment-specific
    /// checks (including patch scope and task operations) still run at dispatch.
    pub(crate) fn available_to_subagents(self) -> bool {
        matches!(
            self,
            Self::AgentCommunication
                | Self::OwnTask
                | Self::ReadSearch
                | Self::CodeModeControl
                | Self::Shell
                | Self::StructuredEdit
        )
    }

    /// Discovery labels describe the existing class, never grant authority.
    pub(crate) fn native_capability_group(self) -> Option<&'static str> {
        match self {
            Self::AgentCommunication => Some("Native agent communication"),
            Self::OwnTask => Some("Native task state"),
            Self::RootTaskControl => Some("Native task control"),
            Self::ReadSearch => Some("Native read/search"),
            Self::CodeModeControl => Some("Native orchestration"),
            Self::Shell => Some("Native shell/process execution"),
            Self::StructuredEdit => Some("Native structured edits"),
            Self::DynamicExternal | Self::Unknown => None,
        }
    }
}

/// Turn-local capability refusals are diagnostic evidence, not evidence that
/// the refused operation was an assignment requirement.
#[derive(Default)]
pub(crate) struct CapabilityRefusals(std::sync::Mutex<CapabilityRefusalLog>);

#[derive(Default)]
struct CapabilityRefusalLog {
    entries: Vec<CapabilityRefusal>,
    undisplayed_edit: bool,
    undisplayed_work_refusal: bool,
    unresolved_undisplayed_work: bool,
}

struct CapabilityRefusal {
    tool: String,
    is_edit: bool,
    followed_by_work: bool,
    /// The one refused target of a tool the assignment may otherwise use; `None`
    /// when the assignment may not use that tool at all.
    target: Option<String>,
}

impl CapabilityRefusals {
    /// Limit target detail, not the unresolved state used at completion.
    const TARGET_LIMIT: usize = 8;

    fn log(&self) -> std::sync::MutexGuard<'_, CapabilityRefusalLog> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn record(&self, tool: &str, class: TypedToolClass) {
        self.record_refusal(tool, class, None);
    }

    /// A refusal of one target; the assignment keeps the tool for permitted targets.
    pub(crate) fn record_target(&self, tool: &str, class: TypedToolClass, target: &str) {
        self.record_refusal(tool, class, Some(target));
    }

    fn record_refusal(&self, tool: &str, class: TypedToolClass, target: Option<&str>) {
        let mut log = self.log();
        if let Some(refusal) = log.entries.iter_mut()
            .find(|refusal| refusal.tool == tool && refusal.target.as_deref() == target)
        {
            refusal.followed_by_work = false;
            return;
        }
        let is_edit = class == TypedToolClass::StructuredEdit;
        if target.is_some()
            && log.entries.iter().filter(|refusal| refusal.target.is_some()).count() >= Self::TARGET_LIMIT
        {
            if is_edit {
                log.undisplayed_edit = true;
            } else {
                log.undisplayed_work_refusal = true;
                log.unresolved_undisplayed_work = true;
            }
            return;
        }
        log.entries.push(CapabilityRefusal {
            tool: tool.to_string(),
            is_edit,
            followed_by_work: false,
            target: target.map(str::to_owned),
        });
    }

    pub(crate) fn record_permitted_work(&self) {
        let mut log = self.log();
        for refusal in &mut log.entries {
            refusal.followed_by_work = true;
        }
        log.unresolved_undisplayed_work = false;
    }

    /// Bound assignments use exact-attempt criteria; unbound sessions have
    /// no criterion receipt to qualify a refused edit.
    pub(crate) fn apply_to(
        &self,
        assessment: &mut codex_protocol::protocol::TurnCompletionAssessment,
        has_task_binding: bool,
    ) {
        let log = self.log();
        for refusal in &log.entries {
            let tool = &refusal.tool;
            let refused = match &refusal.target {
                Some(target) => format!("`{tool}` on `{target}`"),
                None => format!("`{tool}`"),
            };
            if refusal.is_edit {
                if has_task_binding {
                    assessment.advisories.push(format!(
                        "Refused {refused}; {EDIT_NOT_AUTHORIZED}"
                    ));
                } else {
                    Self::record_gap(
                        assessment,
                        format!("Refused {refused}; {NO_PERMITTED_ROUTE}"),
                        format!("native:capability_refusal:{tool}"),
                    );
                }
            } else if refusal.followed_by_work {
                assessment.advisories.push(format!(
                    "Refused {refused}; {REFUSAL_FOLLOWED_BY_WORK}"
                ));
            } else {
                Self::record_gap(
                    assessment,
                    format!("Refused {refused} {NO_PERMITTED_WORK}"),
                    format!("native:capability_refusal:{tool}"),
                );
            }
        }
        if log.undisplayed_edit {
            let detail = EDIT_TARGETS_OMITTED;
            if has_task_binding {
                assessment.advisories.push(detail.into());
            } else {
                Self::record_gap(assessment, detail.into(), "native:capability_refusal:edit_target_overflow".into());
            }
        }
        if log.unresolved_undisplayed_work {
            Self::record_gap(
                assessment,
                WORK_TARGETS_OMITTED.into(),
                "native:capability_refusal:target_overflow".into(),
            );
        } else if log.undisplayed_work_refusal {
            assessment.advisories.push(
                FOLLOWED_TARGETS_OMITTED.into(),
            );
        }
    }

    fn record_gap(
        assessment: &mut codex_protocol::protocol::TurnCompletionAssessment,
        gap: String,
        evidence: String,
    ) {
        assessment.verification_gaps.push(gap);
        let disposition = crate::task_disposition::TaskSettlement::HandoffWithGaps.record(
            &mut assessment.task_disposition,
            CAPABILITY_REFUSAL_DISPOSITION,
        );
        if !disposition.evidence_refs.contains(&evidence) {
            disposition.evidence_refs.push(evidence);
        }
    }
}

/// One refused assignment tool call. Its only conversion is a no-effects
/// `PermissionDenied` failure, so a refusal cannot end the assignment; terminal
/// outcomes stay with the router's `RequiredOperationBlocked` paths.
#[derive(Debug)]
pub(crate) struct CapabilityDenied {
    semantic_name: String,
    reason: String,
}

const CONTINUE_WITHIN_CAPABILITIES: &str = concat!(
    "Continue ready work through permitted routes, such as native read/search or already-authorized scoped apply_patch. ",
    "For required work still blocked, report the exact gap, blocker and available evidence in your receipt if bound to an assignment, otherwise in your final report.",
);

impl CapabilityDenied {
    /// A refusal found by a runtime owner that re-checks the assignment after the
    /// router.
    pub(crate) fn new(semantic_name: &str, reason: impl Into<String>) -> Self {
        Self { semantic_name: semantic_name.to_string(), reason: reason.into() }
    }

    /// The one model-facing refusal envelope, so every route reports the same cause.
    pub(crate) fn tool_failure(&self) -> codex_protocol::tool_failure::ToolFailure {
        let CapabilityDenied { semantic_name, reason } = self;
        let mut failure = codex_protocol::tool_failure::ToolFailure::no_effects(
            codex_protocol::tool_failure::ToolFailureCode::PermissionDenied,
            format!("{semantic_name}: {reason}"),
        );
        failure.details = Some(serde_json::json!({"denial_kind":"capability_denied"}));
        failure.safe_next_actions.push(
            CONTINUE_WITHIN_CAPABILITIES.into(),
        );
        failure
    }
}

impl From<CapabilityDenied> for crate::FunctionCallError {
    fn from(denied: CapabilityDenied) -> Self {
        Self::structured(denied.tool_failure())
    }
}

/// Both dispatch and publication must check the current authorization. The
/// latter also verifies attempt liveness and every affected endpoint.
pub(crate) fn require_patch_authority(
    authorization: Option<&codex_agent_task_store::AgentTaskAuthorization>,
) -> Result<(), String> {
    let authorization = authorization.ok_or_else(||
        UNBOUND_WRITE_REFUSAL.to_string())?;
    let assignment = &authorization.assignment;
    let amendment = authorization.current_attempt.amendment.as_ref();
    codex_agent_task_store::require_write_contract(assignment, amendment)
        .map_err(|error| error.to_string())?;
    // Read-only attempts intentionally carry no source baseline.
    if assignment.write_scope.is_empty() {
        return Err(READ_ONLY_WRITE_REFUSAL.into());
    }
    codex_agent_task_store::dispatch_manifest(assignment, amendment)
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// Classes come from host registration, not task prose. Worker commands inherit
/// turn permissions; native source edits use the scope-checked patch owner.
/// A refusal denies this call only: the worker keeps its turn, so it can use a
/// permitted route or report the blocker instead of losing its completed work.
pub(crate) fn authorize_assignment_tool(
    authorization: Option<&codex_agent_task_store::AgentTaskAuthorization>,
    class: TypedToolClass,
    semantic_name: &str,
    payload: &crate::tools::context::ToolPayload,
) -> Result<(), CapabilityDenied> {
    let refused = |reason: &str| CapabilityDenied::new(semantic_name, reason);
    if matches!(semantic_name, "spawn_agent" | "followup_task") {
        return Err(refused(DELEGATION_REFUSAL));
    }
    match class {
        TypedToolClass::ReadSearch | TypedToolClass::Shell | TypedToolClass::AgentCommunication
        | TypedToolClass::CodeModeControl => Ok(()),
        TypedToolClass::OwnTask => {
            let grouped_gate = semantic_name == "agent_task" && match payload {
                crate::tools::context::ToolPayload::Function { arguments, .. } =>
                    serde_json::from_str::<serde_json::Value>(arguments).ok()
                        .and_then(|value| value.get("operation").and_then(|value| value.as_str()).map(str::to_owned))
                        .is_some_and(|operation| operation == "set_gate"),
                _ => true,
            };
            if semantic_name == "set_agent_gate" || grouped_gate {
                Err(refused(GATE_REFUSAL))
            } else { Ok(()) }
        }
        TypedToolClass::StructuredEdit if semantic_name == "apply_patch" => {
            require_patch_authority(authorization)
                .map_err(|reason| CapabilityDenied::new(semantic_name, reason))
        }
        TypedToolClass::RootTaskControl => Err(refused(CONTRACT_REFUSAL)),
        _ => Err(refused(EXTERNAL_TOOL_REFUSAL)),
    }
}
