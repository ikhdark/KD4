use std::borrow::Cow;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::hash::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;

use codex_extension_api::ConversationHistoryRequirement;
use codex_extension_api::FunctionCallError;
use codex_extension_api::ToolCall;
use codex_extension_api::ToolExecutor;
use codex_extension_api::ToolExecutorFuture;
use codex_extension_api::ToolName;
use codex_extension_api::ToolPayload;
use codex_extension_api::ToolSpec;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;

use crate::catalog::SkillAuthority;
use crate::catalog::SkillCatalog;
use crate::catalog::SkillCatalogEntry;
use crate::render::truncate_catalog_skill_description;
use crate::render::truncate_utf8_to_bytes;

use super::MAX_HANDLE_BYTES;
use super::SkillToolAuthority;
use super::SkillToolContext;
use super::external_json_output;
use super::is_bounded_handle;
use super::parse_args;
use super::read::serialized_len;
use super::skill_function_tool;
use super::skill_tool_name;

const TOOL_NAME: &str = "list";
const MAX_WARNINGS: usize = 4;
const MAX_WARNING_BYTES: usize = 256;
const MAX_LIST_RESPONSE_BYTES: usize = 8_000;
const MAX_CACHED_PROJECTIONS: usize = 4;
// Preserve the legacy cursor's byte width by versioning the separator.
const CURSOR_SEPARATOR: char = '.';
const CURSOR_HASH_DIGITS: usize = 16;
const MAX_CURSOR_OFFSET_DIGITS: usize = 20;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListArgs {
    authority: SkillToolAuthority,
    cursor: Option<String>,
    /// Exact, case-sensitive skill name. Mutually exclusive with query.
    name: Option<String>,
    /// ASCII-case-insensitive substring of a skill's name or description.
    query: Option<String>,
}

#[derive(Clone, Debug, Eq, Hash, JsonSchema, PartialEq, Serialize)]
#[schemars(deny_unknown_fields)]
struct ListedSkill<'a> {
    authority: SkillToolAuthority,
    package: &'a str,
    name: &'a str,
    description: Cow<'a, str>,
    main_resource: &'a str,
}

#[derive(Debug, Eq, JsonSchema, PartialEq, Serialize)]
#[schemars(deny_unknown_fields)]
struct ListResponse<'a> {
    skills: Vec<ListedSkill<'a>>,
    warnings: Vec<String>,
    warnings_omitted: usize,
    next_cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    search_complete: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    discovery_blocked: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    discovery_incomplete: Option<bool>,
}

#[derive(Clone)]
pub(super) struct ListTool {
    pub(super) context: SkillToolContext,
}

impl ToolExecutor<ToolCall> for ListTool {
    fn tool_name(&self) -> ToolName {
        skill_tool_name(TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        skill_function_tool::<ListArgs, ListResponse>(
            TOOL_NAME,
            "List a page of enabled skills owned by the requested authority. Only orchestrator-owned skills are currently supported. Use name for an exact name or query for a substring search (not both, at most 256 bytes). search_complete=false means no-match is not definitive, even without a next_cursor if discovery skipped malformed records. discovery_incomplete=true means this catalog is not authoritative for absence. discovery_blocked=true means this bounded attempt encountered repeated pagination, not a permanent block; known skills remain readable. Returns opaque package and main-resource handles for skills.read. Pass next_cursor back as cursor with the same filters to continue or retry incomplete discovery; restart from the first page if stale. Complete skills take precedence over advisory warnings. Warnings are reported on the first page or when advancing discovery changes them; warnings_omitted counts distinct warnings that could not be included on such a page. An explicit first-page request retries failed discovery. Reuse a completed enumeration only with the same catalog generation, filters, authority, and access scope.",
        )
    }

    fn conversation_history_requirement(
        &self,
        _payload: &ToolPayload,
    ) -> ConversationHistoryRequirement {
        ConversationHistoryRequirement::None
    }

    fn handle(&self, call: ToolCall) -> ToolExecutorFuture<'_> {
        Box::pin(async move {
            let args: ListArgs = parse_args(&call)?;
            if (args.name.is_some() && args.query.is_some())
                || [&args.name, &args.query]
                    .into_iter()
                    .flatten()
                    .any(|value| value.trim().is_empty() || value.len() > 256)
            {
                return Err(FunctionCallError::RespondToModel(
                    "skills.list accepts either name or query, each nonempty and at most 256 bytes".to_string(),
                ));
            }
            // Reject malformed cursors before even inspecting the discovery cache.
            let cursor = args.cursor.as_deref().map(parse_cursor).transpose()?;
            let start = cursor.map_or(0, |cursor| cursor.offset);
            let authority = args.authority.into_authority();
            let current_generation = || {
                self.context.mcp_resources.as_deref().and_then(|resources| {
                    resources.server_cache_key(super::CODEX_APPS_MCP_SERVER_NAME)
                })
            };
            let snapshot_generation = current_generation();
            let mut catalog = if cursor.is_some() {
                self.context.catalog(&call.turn_id, args.authority).await
            } else {
                self.context.retry_catalog(&call.turn_id, args.authority).await
            };
            let projections = &self.context.thread_state.list_projections;
            let mut projection = projections.get(&catalog, &args, &authority);
            let mut report_warnings = cursor.is_none();
            if let Some(cursor) = cursor {
                if start > projection.rows.len() {
                    return Err(invalid_cursor());
                }
                if !projection.matches_cursor(&catalog, &args, cursor) {
                    return Err(stale_cursor());
                }
            }

            // Serve useful known rows immediately, preserving the continuation
            // for a future page that exhausts the known matches.
            if catalog.continuation.is_some() && start == projection.rows.len() {
                // An empty result from a replacement cache is not completion
                // of this traversal, even when the cursor has an empty prefix.
                if current_generation() != snapshot_generation {
                    return Err(stale_cursor());
                }
                let continued = self.context.continue_catalog(&call.turn_id, &catalog).await;
                if current_generation() != snapshot_generation {
                    return Err(stale_cursor());
                }
                report_warnings |= continued.warnings != catalog.warnings;
                catalog = continued;
                projection = projections.get(&catalog, &args, &authority);
                if let Some(cursor) = cursor
                    && !projection.matches_cursor(&catalog, &args, cursor)
                {
                    return Err(stale_cursor());
                }
            }
            let search_complete = (args.name.is_some() || args.query.is_some())
                .then_some(catalog.is_complete() && projection.all_handles_listable);
            let budget = call.response_byte_budget(MAX_LIST_RESPONSE_BYTES);
            let response = page_response(
                &catalog, &projection, start, budget, search_complete, report_warnings,
            )?;

            external_json_output(&response)
        })
    }
}

fn invalid_cursor() -> FunctionCallError {
    FunctionCallError::RespondToModel("skills.list cursor is invalid".to_string())
}

fn stale_cursor() -> FunctionCallError {
    FunctionCallError::RespondToModel(
        "skills.list cursor is stale; restart from the first page".to_string(),
    )
}

#[derive(Clone, Copy)]
struct ListCursor {
    fingerprint: u64,
    offset: usize,
    legacy: bool,
}

fn parse_cursor(cursor: &str) -> Result<ListCursor, FunctionCallError> {
    if cursor.len() > CURSOR_HASH_DIGITS + 1 + MAX_CURSOR_OFFSET_DIGITS {
        return Err(invalid_cursor());
    }
    let (fingerprint, offset, legacy) = match cursor.split_once(CURSOR_SEPARATOR) {
        Some((fingerprint, offset)) => (fingerprint, offset, false),
        None => {
            let (fingerprint, offset) = cursor.split_once(':').ok_or_else(invalid_cursor)?;
            (fingerprint, offset, true)
        }
    };
    if fingerprint.is_empty()
        || fingerprint.len() > CURSOR_HASH_DIGITS
        || (!legacy && fingerprint.len() != CURSOR_HASH_DIGITS)
        || !fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit())
        || offset.is_empty()
        || offset.len() > MAX_CURSOR_OFFSET_DIGITS
        || !offset.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(invalid_cursor());
    }
    Ok(ListCursor {
        fingerprint: u64::from_str_radix(fingerprint, 16).map_err(|_| invalid_cursor())?,
        offset: offset.parse().map_err(|_| invalid_cursor())?,
        legacy,
    })
}

#[derive(Default)]
pub(crate) struct ListProjections(Mutex<VecDeque<CachedProjection>>);

struct CachedProjection {
    // Do not retain a stale catalog or keep an immutable snapshot alive just
    // for listing. The weak identity cannot alias a replacement snapshot.
    catalog: Weak<SkillCatalog>,
    authority: SkillToolAuthority,
    name: Option<String>,
    query: Option<String>,
    projection: Arc<ListProjection>,
}

impl CachedProjection {
    fn matches(&self, catalog: &Weak<SkillCatalog>, args: &ListArgs) -> bool {
        self.catalog.ptr_eq(catalog)
            && self.authority == args.authority
            && self.name == args.name
            && self.query == args.query
    }
}

impl ListProjections {
    fn get(
        &self,
        catalog: &Arc<SkillCatalog>,
        args: &ListArgs,
        authority: &SkillAuthority,
    ) -> Arc<ListProjection> {
        let identity = Arc::downgrade(catalog);
        let cached = |cache: &VecDeque<CachedProjection>| {
            cache
                .iter()
                .find(|entry| entry.matches(&identity, args))
                .map(|entry| Arc::clone(&entry.projection))
        };
        {
            let cache = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(projection) = cached(&cache) {
                return projection;
            }
        }

        // Never hold the cache lock while projecting a potentially large catalog.
        let projection = Arc::new(ListProjection::build(catalog, args, authority));
        let mut cache = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(projection) = cached(&cache) {
            return projection;
        }
        cache.retain(|entry| entry.catalog.strong_count() != 0);
        if cache.len() == MAX_CACHED_PROJECTIONS {
            cache.pop_back();
        }
        cache.push_front(CachedProjection {
            catalog: identity,
            authority: args.authority,
            name: args.name.clone(),
            query: args.query.clone(),
            projection: Arc::clone(&projection),
        });
        projection
    }
}

struct ListProjection {
    rows: Vec<usize>,
    warning_rows: Vec<usize>,
    warning_count: usize,
    // Element N fingerprints the first N visible rows for these exact filters.
    prefix: Vec<u64>,
    all_handles_listable: bool,
}

impl ListProjection {
    fn build(catalog: &SkillCatalog, args: &ListArgs, authority: &SkillAuthority) -> Self {
        let contains = |text: &str, query: &str| {
            text.as_bytes()
                .windows(query.len())
                .any(|part| part.eq_ignore_ascii_case(query.as_bytes()))
        };
        let mut hasher = DefaultHasher::new();
        (args.authority, args.name.as_deref(), args.query.as_deref()).hash(&mut hasher);
        let mut seen_warnings = HashSet::new();
        let mut warning_rows = Vec::new();
        for (index, warning) in catalog.warnings.iter().enumerate() {
            if seen_warnings.insert(warning.as_str()) && warning_rows.len() < MAX_WARNINGS {
                warning_rows.push(index);
            }
        }
        let mut projection = Self {
            rows: Vec::new(),
            warning_rows,
            warning_count: seen_warnings.len(),
            prefix: vec![hasher.finish()],
            all_handles_listable: true,
        };

        for (index, entry) in catalog.entries.iter().enumerate() {
            if !entry.enabled || &entry.authority != authority {
                continue;
            }
            if !is_listable(entry) {
                // Even an unreturnable entry outside the known matches means a
                // negative search cannot be represented as definitive.
                projection.all_handles_listable = false;
                continue;
            }
            if args.name.as_ref().is_some_and(|name| entry.name != *name)
                || args.query.as_deref().is_some_and(|query| {
                    !contains(&entry.name, query)
                        && !contains(&entry.description, query)
                        && !entry
                            .short_description
                            .as_deref()
                            .is_some_and(|text| contains(text, query))
                })
            {
                continue;
            }
            projection.rows.push(index);
            listed_skill(entry).hash(&mut hasher);
            projection.prefix.push(hasher.finish());
        }
        projection
    }

    fn matches_cursor(&self, catalog: &SkillCatalog, args: &ListArgs, cursor: ListCursor) -> bool {
        if cursor.legacy {
            // The prior opaque format hashed a slice with a length prefix.
            // Keep old cursors usable, but only newly issued ones use the table.
            return self.rows.get(..cursor.offset).is_some_and(|prefix| {
                let listed = prefix
                    .iter()
                    .map(|&index| listed_skill(&catalog.entries[index]))
                    .collect::<Vec<_>>();
                super::read::value_fingerprint(&(
                    args.name.as_deref(),
                    args.query.as_deref(),
                    listed.as_slice(),
                )) == cursor.fingerprint
            });
        }
        self.prefix.get(cursor.offset) == Some(&cursor.fingerprint)
    }
}

fn page_response<'a>(
    catalog: &'a SkillCatalog,
    projection: &ListProjection,
    start: usize,
    budget: usize,
    search_complete: Option<bool>,
    report_warnings: bool,
) -> Result<ListResponse<'a>, FunctionCallError> {
    let count = projection.rows.len();
    let incomplete = catalog.continuation.is_some();
    let mut response = ListResponse {
        skills: Vec::new(),
        warnings: Vec::new(),
        warnings_omitted: if report_warnings { projection.warning_count } else { 0 },
        next_cursor: None,
        search_complete,
        discovery_blocked: catalog.discovery_blocked().then_some(true),
        discovery_incomplete: (!catalog.is_complete()).then_some(true),
    };
    // Start with the real response envelope, then account for each new JSON
    // value, comma and decimal-width change without re-escaping prior rows.
    let envelope_bytes = serialized_len(&response)?;
    let cursor_extra = |end| {
        if end < count || incomplete {
            // The fixed ASCII cursor grows only with the offset. Replacing
            // JSON null with the quoted string adds this many bytes.
            CURSOR_HASH_DIGITS + 1 + decimal_digits(end) + 2 - 4
        } else {
            0
        }
    };
    let mut rows_bytes = 0_usize;
    for (index, &entry) in projection.rows.iter().enumerate().skip(start) {
        let mut skill = listed_skill(&catalog.entries[entry]);
        let comma = usize::from(!response.skills.is_empty());
        let page_without_row = envelope_bytes + rows_bytes + comma + cursor_extra(index + 1);
        let mut skill_bytes = serialized_len(&skill)?;
        if page_without_row.saturating_add(skill_bytes) > budget {
            if !response.skills.is_empty() {
                break;
            }
            // A single long description must not hide its intact handles.
            skill.description = Cow::Borrowed("");
            skill_bytes = serialized_len(&skill)?;
            if page_without_row.saturating_add(skill_bytes) > budget {
                return Err(FunctionCallError::RespondToModel(
                    "skills.list response budget leaves no room for a complete skill; increase the output budget".to_string(),
                ));
            }
        }
        response.skills.push(skill);
        rows_bytes += comma + skill_bytes;
    }

    let end = start + response.skills.len();
    let mut used_bytes = envelope_bytes + rows_bytes + cursor_extra(end);
    if used_bytes > budget {
        return Err(FunctionCallError::RespondToModel(
            "skills.list response budget is too small".to_string(),
        ));
    }
    // Pack warnings only after the complete skill rows, not before each row.
    for &index in projection.warning_rows.iter().filter(|_| report_warnings) {
        let warning = &catalog.warnings[index];
        let warning = if warning.len() <= MAX_WARNING_BYTES {
            warning.clone()
        } else {
            let (prefix, _) = truncate_utf8_to_bytes(warning, MAX_WARNING_BYTES - 3);
            format!("{prefix}...")
        };
        let omitted = response.warnings_omitted - 1;
        let digit_reduction =
            decimal_digits(response.warnings_omitted) - decimal_digits(omitted);
        let candidate_bytes = used_bytes - digit_reduction
            + usize::from(!response.warnings.is_empty())
            + serialized_len(&warning)?;
        if candidate_bytes > budget {
            break;
        }
        response.warnings.push(warning);
        response.warnings_omitted = omitted;
        used_bytes = candidate_bytes;
    }
    response.next_cursor = (end < count || incomplete).then(|| {
        let fingerprint = projection.prefix[end];
        format!("{fingerprint:016x}{CURSOR_SEPARATOR}{end}")
    });
    Ok(response)
}

fn decimal_digits(value: usize) -> usize {
    value.checked_ilog10().map_or(1, |log| log as usize + 1)
}

fn is_listable(entry: &SkillCatalogEntry) -> bool {
    SkillToolAuthority::from_authority(&entry.authority).is_some()
        && is_bounded_handle(&entry.id.0, MAX_HANDLE_BYTES)
        && is_bounded_handle(entry.main_prompt.as_str(), MAX_HANDLE_BYTES)
}

fn listed_skill(entry: &SkillCatalogEntry) -> ListedSkill<'_> {
    ListedSkill {
        authority: SkillToolAuthority::Orchestrator,
        package: &entry.id.0,
        name: &entry.name,
        description: truncate_catalog_skill_description(
            entry
                .short_description
                .as_deref()
                .unwrap_or(&entry.description),
        ),
        main_resource: entry.main_prompt.as_str(),
    }
}

