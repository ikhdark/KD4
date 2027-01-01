use codex_tools::JsonSchema;
use codex_tools::LoadableToolSpec;
use codex_tools::TOOL_SEARCH_DEFAULT_LIMIT;
use codex_tools::TOOL_SEARCH_TOOL_NAME;
use codex_tools::ToolSearchInfo;
use codex_tools::ToolSpec;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use super::MAX_TOOL_SEARCH_LIMIT;

const TOOL_SEARCH_QUERY_DESCRIPTION: &str =
    "Short capability terms or exact tool names. +term requires positive callable evidence unless it is a known source-only label. Source-only labels constrain matches but never count toward callable evidence. source:<canonical namespace> (also +source:) restricts membership to that namespace (scope tokens appear in the source catalog; shared namespaces may contain several connectors). At most one scope; omit it for broad discovery. Name-only batches return available exact tools and report unknown snake_case names; wholly unknown name lookups fail. Mixed capability queries retain identifiers as task terms, not fuzzy callable aliases. Must not exceed 4,096 UTF-8 bytes.";

fn tool_search_limit_description() -> String {
    format!(
        "Maximum number of relevant tools to return and activate. \
        Weak matches return names only, without activation; refine the query or resolve an exact name. \
        Must be an integer from 1 through {MAX_TOOL_SEARCH_LIMIT}. \
        Defaults to {TOOL_SEARCH_DEFAULT_LIMIT}, except an entire query uniquely identifying one callable defaults to that callable only. \
        An explicit limit preserves broader requests."
    )
}

const TOOL_SEARCH_REUSE_GUIDANCE: &str =
    "Repeat a search when you need a current enumeration. \
    The runtime may reuse a complete result only when it matches the current request and discovery context. \
    Failed or incomplete discovery remains retryable; refine the query or increase the limit for omitted matches, and resolve exact names for omitted contracts.";

const TOOL_SEARCH_SCOPE_GUIDANCE: &str =
    "The root's latest <tool_search_sources> lists sources and, when spawn is available, worker eligibility, not grants. \
    Workers search only their own catalog; `worker_scope` in reason_codes does not confirm that a hidden tool exists.";

fn tool_search_description() -> String {
    format!(
        "# Tool discovery\n\n\
        Searches deferred tool metadata with BM25. \
        Discovery runs inside exec: matches can be resolved and invoked in the same cell when their arguments are already known, and activated capabilities stay available inside exec. \
        Discovery never adds top-level tools. \
        Inside exec, an exact deferred-tool name may be resolved and called without a prior search; the router resolves and activates that registered capability atomically.\n\n\
        {TOOL_SEARCH_REUSE_GUIDANCE}\n\n\
        {TOOL_SEARCH_SCOPE_GUIDANCE} \
        Use `{TOOL_SEARCH_TOOL_NAME}` to discover or disambiguate deferred capabilities. \
        For MCP tool discovery, always use `{TOOL_SEARCH_TOOL_NAME}` instead of `mcp_resources`."
    )
}

pub(crate) fn create_tool_search_tool() -> ToolSpec {
    let properties = BTreeMap::from([
        (
            "query".to_string(),
            JsonSchema::string(Some(TOOL_SEARCH_QUERY_DESCRIPTION.to_string())),
        ),
        (
            "limit".to_string(),
            JsonSchema {
                minimum: Some(serde_json::Number::from(1_u64)),
                maximum: Some(serde_json::Number::from(MAX_TOOL_SEARCH_LIMIT)),
                ..JsonSchema::integer(Some(tool_search_limit_description()))
            },
        ),
    ]);

    let description = tool_search_description();
    ToolSpec::ToolSearch {
        execution: codex_tools::CodeModeToolSearchStatus::EXECUTION.to_string(),
        description,
        parameters: JsonSchema::object(
            properties,
            Some(vec!["query".to_string()]),
            Some(false.into()),
        ),
    }
}

pub(crate) fn render_tool_search_sources<'a>(
    search_infos: impl IntoIterator<Item = (&'a ToolSearchInfo, Option<&'static str>)>,
) -> String {
    let mut scopes = BTreeMap::<&str, BTreeSet<&str>>::new();
    let mut owners = BTreeMap::<&str, BTreeSet<Option<&str>>>::new();
    let mut source_descriptions = BTreeMap::<&str, Option<&str>>::new();
    let mut has_unnamed_tools = false;
    let mut has_capability_groups = false;
    for (info, capability_group) in search_infos {
        let scope = canonical_source(info);
        let (name, description) = match &info.source_info {
            Some(source) => (Some(source.name.as_str()), source.description.as_deref()),
            None => {
                has_capability_groups |= capability_group.is_some();
                (capability_group, None)
            }
        };
        scopes.entry(name.unwrap_or("")).or_default().insert(scope);
        owners.entry(scope).or_default().insert(name);
        if let Some(name) = name {
            source_descriptions
                .entry(name)
                .and_modify(|existing| {
                    // A display name can span multiple canonical sources.
                    // Choose a representative description independently of
                    // which callable is encountered first.
                    if let Some(candidate) = description
                        && existing.is_none_or(|current| candidate < current)
                    {
                        *existing = Some(candidate);
                    }
                })
                .or_insert(description);
        } else {
            has_unnamed_tools = true;
        }
    }
    let scope_label = |name: &str| {
        let Some(tokens) = scopes.get(name) else {
            return String::new();
        };
        let mut bytes = 0;
        let labels = tokens
            .iter()
            .take(8)
            .filter_map(|scope| {
                let label = format!(
                    "source:{scope}{}",
                    if owners[scope].len() > 1 {
                        " (shared)"
                    } else {
                        ""
                    }
                );
                bytes += label.len();
                (bytes <= 512).then_some(label)
            })
            .collect::<Vec<_>>();
        let omitted = tokens.len() - labels.len();
        format!(
            " [{}{}]",
            labels.join(", "),
            if omitted == 0 {
                String::new()
            } else {
                format!("; {omitted} more scopes")
            }
        )
    };

    if source_descriptions.is_empty() {
        if has_unnamed_tools {
            format!(
                "- Deferred built-in or extension tools{} (named source metadata is unavailable; these deferred tools remain searchable).",
                scope_label("")
            )
        } else {
            String::new()
        }
    } else {
        let mut source_descriptions = source_descriptions
            .into_iter()
            .map(|(name, description)| match description {
                Some(description) => format!(
                    "- {name}{}: {}",
                    scope_label(name),
                    catalog_summary(description)
                ),
                None => format!("- {name}{}", scope_label(name)),
            })
            .collect::<Vec<_>>();
        if has_unnamed_tools {
            source_descriptions.push(format!(
                "- Deferred built-in or extension tools{}",
                scope_label("")
            ));
        }
        // Charge separators as well as prose so a large connector catalog
        // cannot grow this model-visible contribution beyond the shared cap.
        for description in &mut source_descriptions {
            description.push('\n');
        }
        crate::tools::spec_plan::apply_fair_description_budget(&mut source_descriptions);
        let listing = source_descriptions.concat();
        let listing = listing.trim_end();
        if has_capability_groups {
            format!("{listing}\nNative groups follow authorization classes; membership is not a permission grant.")
        } else {
            listing.to_string()
        }
    }
}

/// The catalog only advertises that a source exists. Its complete description
/// stays on the loadable namespace instead of recurring in every context window.
fn catalog_summary(description: &str) -> std::borrow::Cow<'_, str> {
    const MAX_BYTES: usize = 256;
    let description = description.trim();
    let first = description
        .split("\n\n")
        .next()
        .unwrap_or_default()
        .trim_end();
    let first = &first[..first.floor_char_boundary(MAX_BYTES.min(first.len()))];
    if first.len() == description.len() {
        return description.into();
    }
    format!("{first} [abridged; the source's full description loads with its tools]").into()
}

pub(crate) fn canonical_source(info: &ToolSearchInfo) -> &str {
    match info.entry.output.as_ref() {
        LoadableToolSpec::Namespace(namespace) => &namespace.name,
        LoadableToolSpec::Function(tool) => &tool.name,
    }
}

