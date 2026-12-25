//! Owns the cross-field rules added to exported TypeScript types.

use std::fs;
use std::path::Path;

use anyhow::Context;
use anyhow::Result;
use codex_app_server_protocol_types as types;
use types::schema_support::HarmlessValues;
use types::schema_support::UnsupportedField;
use types::schema_support::params_types_with_unsupported_fields;
use types::schema_support::rpc_envelope_forbidden_fields;
use types::schema_support::unsupported_fields;
use serde_json::json;

use super::declaration_scanner::split_type_alias;

fn unsupported_member(field: &UnsupportedField) -> String {
    let harmless = match &field.harmless {
        HarmlessValues::Null => "null".to_string(),
        HarmlessValues::NullOrFalse => "false | null".to_string(),
        HarmlessValues::NullOrEmptyArray => "[] | null".to_string(),
        HarmlessValues::LegacyPermission { value, .. } => format!("{} | null", value()),
        HarmlessValues::DefaultCollaborationMode => format!(
            "{{ mode: {}, settings: {{ model?: string | null, reasoning_effort?: ReasoningEffort | null }} }} | null",
            json!(types::ModeKind::Default),
        ),
    };
    format!("{}?: {harmless}", field.name)
}

/// The members for unsupported fields of a params type, in the order given.
fn unsupported(params_type: &str, names: &[&str]) -> Result<String> {
    let members = names
        .iter()
        .map(|name| {
            unsupported_fields(params_type)
                .find(|field| field.name == *name)
                .map(unsupported_member)
                .with_context(|| format!("{params_type}.{name} is not an unsupported field"))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(members.join(", "))
}

fn type_alias_missing(name: &impl std::fmt::Display) -> String {
    format!("Expected a generated type alias for {name}")
}

// ts-rs emits the shared payload shapes. Narrow only the messages whose wire
// contracts constrain those shapes, keeping the generated fields and imports.
pub(in crate::export) fn apply_wire_constraints(v2: &Path, experimental_api: bool) -> Result<()> {
    let root = v2.parent().context("missing protocol export root")?;
    for name in ["ClientRequest", "ServerRequest", "ClientNotification", "ServerNotification"] {
        let path = root.join(format!("{name}.ts"));
        let content = fs::read_to_string(&path)?;
        let (prefix, body, suffix) = split_type_alias(&content)
            .with_context(|| type_alias_missing(&name))?;
        let trace = name.ends_with("Request")
            .then(|| r#"trace?: import("./W3cTraceContext").W3cTraceContext | null"#.to_string());
        let forbidden = rpc_envelope_forbidden_fields(name)
            .with_context(|| format!("Expected an RPC envelope for {name}"))?;
        let fields = trace.into_iter()
            .chain(forbidden.iter().map(|field| format!("{field}?: never")))
            .collect::<Vec<_>>()
            .join(", ");
        fs::write(path, format!("{prefix}({body}) & {{ {fields} }}{suffix}"))?;
    }
    let stdin = "({ deltaBase64: string } | { closeStdin: true })";
    let marketplace = "({ marketplacePath: string, remoteMarketplaceName?: null } | { marketplacePath?: null, remoteMarketplaceName: string })";
    let hook_scope = format!(
        "({{ run: {{ scope: {} }} }} | {{ run: {{ scope: {} }}, turnId: string }})",
        json!(types::HookScope::Thread),
        json!(types::HookScope::Turn),
    );
    let hook_preview = format!(
        "{hook_scope} & {{ run: {{ status: {}, entries: [], completedAt: null, durationMs: null }} }}",
        json!(types::HookRunStatus::Running),
    );
    let output_read = format!(
        "({{ status: {}, dataBase64: string, captureComplete: boolean }} | {{ status: {} | {}, dataBase64: null, captureComplete: null, nextCursor: null }})",
        json!(types::ThreadCommandOutputReadStatus::Available),
        json!(types::ThreadCommandOutputReadStatus::Incomplete),
        json!(types::ThreadCommandOutputReadStatus::Unavailable),
    );
    let completed_turn = format!(
        r#"{{ turn: {{ status: Exclude<Turn["status"], {}> }} }}"#,
        json!(types::TurnStatus::InProgress),
    );
    let completed_item = format!(
        r#"{{ item: Exclude<ThreadItem, {{ type: "mcpToolCall" }}> | (Extract<ThreadItem, {{ type: "mcpToolCall" }}> & {{ status: Exclude<Extract<ThreadItem, {{ type: "mcpToolCall" }}>["status"], {}> }}) }}"#,
        json!(types::McpToolCallStatus::InProgress),
    );
    let accept = json!(types::McpServerElicitationAction::Accept);
    let elicitation = format!(
        "({{ action: {accept} }} | {{ action: Exclude<McpServerElicitationAction, {accept}>, content?: null }})"
    );
    // Preserve the existing internal desktop/cloud binding, without making
    // an omitted serde-default bool mandatory for ordinary clients.
    let thread_start = format!(
        "{{ {}, /** @internal */ experimentalRawEvents?: boolean }}",
        unsupported("ThreadStartParams", &["ephemeral", "disabledPluginIds"])?,
    );
    let thread_fork = format!("{{ {} }}", unsupported("ThreadForkParams", &["ephemeral"])?);
    let turn_start = format!(
        "{{ {} }}",
        unsupported("TurnStartParams", &["toolOutput", "disabledPluginIds", "collaborationMode"])?,
    );
    let turn_steer = format!(
        concat!(
            "{{ input: [SubmittedUserInput, ...SubmittedUserInput[]], {} }}",
            " & ({{ queuedSubmissionId?: null, expectedRevision?: null }}",
            " | {{ queuedSubmissionId: string, expectedRevision: number }})",
        ),
        unsupported("TurnSteerParams", &["toolOutput"])?,
    );
    let thread_settings = format!(
        "{{ {} }}",
        unsupported("ThreadSettingsUpdateParams", &["disabledPluginIds", "collaborationMode"])?,
    );
    let thread_metadata =
        format!("{{ {} }}", unsupported("ThreadMetadataUpdateParams", &["daybreakEnabled"])?);
    let mcp_resource = format!(
        "{{ {} }}",
        unsupported("McpResourceReadParams", &["originCallId", "target", "connectorId"])?,
    );
    let nonempty_input = "{ input: [SubmittedUserInput, ...SubmittedUserInput[]] }";
    let stable = [
        ("ThreadCommandOutputReadResponse", output_read.as_str()),
        ("ThreadStartParams", thread_start.as_str()),
        ("ThreadForkParams", thread_fork.as_str()),
        ("ThreadResumeParams", r#"{ history?: Array<Exclude<ResponseItem, { type: "other" }>> | null }"#),
        ("TurnStartParams", turn_start.as_str()),
        ("ThreadMetadataUpdateParams", thread_metadata.as_str()),
        ("McpResourceReadParams", mcp_resource.as_str()),
        ("ThreadQueueAddParams", nonempty_input),
        ("ThreadQueueReplaceParams", nonempty_input),
        ("ThreadQueueUpdateParams", nonempty_input),
        ("TurnSteerParams", turn_steer.as_str()),
        (
            "ThreadInjectItemsParams",
            r#"{ items: [Exclude<InjectedResponseItem, { type: "other" | "compaction_trigger" }>, ...Exclude<InjectedResponseItem, { type: "other" | "compaction_trigger" }>[]] }"#,
        ),
        ("ThreadListParams", "({ parentThreadId?: null } | { ancestorThreadId?: null })"),
        ("ProjectListParams", "({ sortKey: ProjectSortKey } | { sortDirection?: null })"),
        ("ConfigReadParams", "{ explainPaths?: [string, ...string[]] | null }"),
        (
            "CommandExecParams",
            concat!(
                "{ command: [string, ...string[]] }",
                " & ({ processId: string } | { tty?: false, streamStdin?: false, streamStdoutStderr?: false, disableTimeout?: false })",
                " & ({ tty: true } | { size?: null })",
                " & ({ disableTimeout?: false } | { timeoutMs?: null })",
                " & ({ disableOutputCap?: false } | { outputBytesCap?: null })",
            ),
        ),
        (
            "CommandExecutionRequestApprovalParams",
            "{ availableDecisions?: [CommandExecutionApprovalDecision, ...CommandExecutionApprovalDecision[]] | null }",
        ),
        ("TurnCompletedNotification", completed_turn.as_str()),
        ("ItemCompletedNotification", completed_item.as_str()),
        ("McpServerElicitationRequestResponse", elicitation.as_str()),
        ("HookStartedNotification", hook_preview.as_str()),
        ("HookCompletedNotification", hook_scope.as_str()),
        ("PluginReadParams", marketplace),
        ("PluginInstallParams", marketplace),
        (
            "PluginShareSaveParams",
            "({ remotePluginId?: null } | { remotePluginId: string, discoverability?: null, shareTargets?: null })",
        ),
        ("CommandExecWriteParams", stdin),
        (
            "McpServerStatus",
            "{ tools: Record<string, Tool & { inputSchema: Record<string, unknown>, outputSchema?: Record<string, unknown> | null }> }",
        ),
    ];
    let experimental = [
        ("ThreadSettingsUpdateParams", thread_settings.as_str()),
        ("ProcessWriteStdinParams", stdin),
        (
            "ProcessSpawnParams",
            "{ command: [string, ...string[]] } & ({ tty: true } | { size?: null })",
        ),
    ];
    for params_type in params_types_with_unsupported_fields() {
        anyhow::ensure!(
            stable.iter().chain(&experimental).any(|(name, _)| *name == params_type),
            "{params_type} has unsupported fields but no TypeScript constraint",
        );
    }
    let constraints = stable.iter().chain(experimental.iter().filter(|_| experimental_api));
    for &(name, constraint) in constraints {
        let path = v2.join(format!("{name}.ts"));
        let content = fs::read_to_string(&path)?;
        let (prefix, body, suffix) = split_type_alias(&content)
            .with_context(|| type_alias_missing(&name))?;
        let legacy = unsupported_fields(name)
            .filter(|field| matches!(field.harmless, HarmlessValues::LegacyPermission { .. }))
            .map(unsupported_member)
            .collect::<Vec<_>>();
        let legacy = if legacy.is_empty() {
            String::new()
        } else {
            format!(" & {{ {} }}", legacy.join(", "))
        };
        let constraint = format!("{constraint}{legacy}");
        for field in unsupported_fields(name) {
            anyhow::ensure!(
                constraint.contains(&unsupported_member(field)),
                "the TypeScript constraint of {name} omits the unsupported field {}",
                field.name,
            );
        }
        fs::write(path, format!("{prefix}{body} & {constraint}{suffix}"))?;
    }
    Ok(())
}
