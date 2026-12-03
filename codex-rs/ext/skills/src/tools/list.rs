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

use crate::catalog::CatalogEntryRef;
use crate::catalog::MAX_QUALIFIED_SKILL_NAME_CHARS;
use crate::catalog::SharedSkillCatalog;
use crate::catalog::SkillAuthority;
use crate::catalog::SkillCatalogEntry;
use crate::catalog::SkillEntriesCheckpoint;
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
const MAX_QUERY_BYTES: usize = 256;
// Every qualified name supported by the provider fits, even when each
// Unicode scalar occupies four bytes in UTF-8.
const MAX_EXACT_NAME_BYTES: usize = MAX_QUALIFIED_SKILL_NAME_CHARS * 4;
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
    /// Enabled inventory entries omitted because no ordinary list page can represent them.
    #[serde(skip_serializing_if = "Option::is_none")]
    entries_omitted: Option<usize>,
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
                || args.name.as_ref().is_some_and(|name| name.trim().is_empty() || name.len() > MAX_EXACT_NAME_BYTES)
                || args.query.as_ref().is_some_and(|query| query.trim().is_empty() || query.len() > MAX_QUERY_BYTES)
            {
                return Err(FunctionCallError::RespondToModel(format!(
                    "skills.list accepts either a nonempty name (at most {MAX_EXACT_NAME_BYTES} bytes) or a nonempty query (at most {MAX_QUERY_BYTES} bytes)"
                )));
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
                if !projection.matches_cursor(&args, cursor) {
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
                // Release this view so the cache can consume its append-only index.
                drop(projection);
                let continued = self.context.continue_catalog(&call.turn_id, &catalog).await;
                if current_generation() != snapshot_generation {
                    return Err(stale_cursor());
                }
                report_warnings |= continued.warnings != catalog.warnings;
                catalog = continued;
                projection = projections.get(&catalog, &args, &authority);
                if let Some(cursor) = cursor
                    && !projection.matches_cursor(&args, cursor)
                {
                    return Err(stale_cursor());
                }
            }
            let search_complete = (args.name.is_some() || args.query.is_some())
                .then_some(catalog.is_complete() && projection.entries_omitted == 0);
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
    // Weak catalog identity is enough for exact cache hits. The entry checkpoint
    // can be reused after that catalog is dropped if its prefix is still shared.
    catalog: Weak<SharedSkillCatalog>,
    checkpoint: SkillEntriesCheckpoint,
    authority: SkillToolAuthority,
    name: Option<String>,
    query: Option<String>,
    projection: Arc<ListProjection>,
}

impl CachedProjection {
    fn matches_args(&self, args: &ListArgs) -> bool {
        self.authority == args.authority && self.name == args.name && self.query == args.query
    }
}

impl ListProjections {
    fn get(
        &self,
        catalog: &Arc<SharedSkillCatalog>,
        args: &ListArgs,
        authority: &SkillAuthority,
    ) -> Arc<ListProjection> {
        let identity = Arc::downgrade(catalog);
        let exact = |cache: &VecDeque<CachedProjection>| {
            cache
                .iter()
                .find(|entry| entry.catalog.ptr_eq(&identity) && entry.matches_args(args))
                .map(|entry| Arc::clone(&entry.projection))
        };
        let prior = {
            let mut cache = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(projection) = exact(&cache) {
                return projection;
            }
            // Newest compatible prefix for these exact filters, from this
            // lineage only. A different generation or a fork cannot reuse it.
            let prior = cache.iter().position(|entry| {
                entry.matches_args(args) && catalog.entries.suffix(&entry.checkpoint).is_some()
            });
            prior.and_then(|index| cache.remove(index))
        };

        // Never hold the cache lock while projecting or hashing inventory.
        let projection = match prior {
            Some(prior) => {
                let mut projection = Arc::unwrap_or_clone(prior.projection);
                // Chosen under the cache lock from this immutable lineage.
                let suffix = catalog.entries.suffix(&prior.checkpoint)
                    .expect("compatible list prefix");
                projection.append(suffix, args, authority);
                projection
            }
            None => {
                let mut projection = ListProjection::new(args);
                projection.append(catalog.entries.iter_refs(), args, authority);
                projection
            }
        };
        let projection = Arc::new(projection);
        let mut cache = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(projection) = exact(&cache) {
            return projection;
        }
        if cache.len() == MAX_CACHED_PROJECTIONS {
            cache.pop_back();
        }
        cache.push_front(CachedProjection {
            catalog: identity,
            checkpoint: catalog.entries.checkpoint(),
            authority: args.authority,
            name: args.name.clone(),
            query: args.query.clone(),
            projection: Arc::clone(&projection),
        });
        projection
    }
}

#[derive(Clone)]
struct ListProjection {
    rows: Vec<CatalogEntryRef>,
    hasher: DefaultHasher,
    // Element N fingerprints the first N visible rows for these exact filters.
    prefix: Vec<u64>,
    entries_omitted: usize,
}

impl ListProjection {
    fn new(args: &ListArgs) -> Self {
        let mut hasher = DefaultHasher::new();
        (args.authority, args.name.as_deref(), args.query.as_deref()).hash(&mut hasher);
        Self {
            rows: Vec::new(),
            prefix: vec![hasher.finish()],
            hasher,
            entries_omitted: 0,
        }
    }

    fn append<'a>(
        &mut self,
        entries: impl IntoIterator<Item = &'a CatalogEntryRef>,
        args: &ListArgs,
        authority: &SkillAuthority,
    ) {
        let contains = |text: &str, query: &str| {
            text.as_bytes()
                .windows(query.len())
                .any(|part| part.eq_ignore_ascii_case(query.as_bytes()))
        };
        for entry in entries {
            if !entry.enabled || &entry.authority != authority {
                continue;
            }
            if !is_listable(entry) {
                // Even an unreturnable entry outside known matches makes a
                // negative search or a supposedly complete inventory unsound.
                self.entries_omitted += 1;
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
            self.rows.push(entry.clone());
            listed_skill(entry).hash(&mut self.hasher);
            self.prefix.push(self.hasher.finish());
        }
    }

    fn matches_cursor(&self, args: &ListArgs, cursor: ListCursor) -> bool {
        if cursor.legacy {
            // The prior opaque format hashed a slice with a length prefix.
            // Keep old cursors usable, but only newly issued ones use the table.
            return self.rows.get(..cursor.offset).is_some_and(|prefix| {
                let listed = prefix
                    .iter()
                    .map(|entry| listed_skill(entry))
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
    catalog: &'a SharedSkillCatalog,
    projection: &'a ListProjection,
    start: usize,
    budget: usize,
    search_complete: Option<bool>,
    report_warnings: bool,
) -> Result<ListResponse<'a>, FunctionCallError> {
    let count = projection.rows.len();
    let can_continue = catalog.continuation.is_some();
    let entries_omitted = (projection.entries_omitted != 0).then_some(projection.entries_omitted);
    let mut seen_warnings = HashSet::new();
    let mut warning_rows = Vec::new();
    if report_warnings {
        for warning in &catalog.warnings {
            if seen_warnings.insert(warning.as_str()) && warning_rows.len() < MAX_WARNINGS {
                warning_rows.push(warning);
            }
        }
    }
    let mut response = ListResponse {
        skills: Vec::new(),
        warnings: Vec::new(),
        warnings_omitted: seen_warnings.len(),
        next_cursor: None,
        search_complete,
        discovery_blocked: catalog.discovery_blocked().then_some(true),
        discovery_incomplete: (!catalog.is_complete() || entries_omitted.is_some()).then_some(true),
        entries_omitted,
    };
    // Start with the real response envelope, then account for each new JSON
    // value, comma and decimal-width change without re-escaping prior rows.
    let envelope_bytes = serialized_len(&response)?;
    let cursor_extra = |end| {
        if end < count || can_continue {
            // The fixed ASCII cursor grows only with the offset. Replacing
            // JSON null with the quoted string adds this many bytes.
            CURSOR_HASH_DIGITS + 1 + decimal_digits(end) + 2 - 4
        } else {
            0
        }
    };
    let mut rows_bytes = 0_usize;
    for (index, entry) in projection.rows.iter().enumerate().skip(start) {
        let mut skill = listed_skill(entry);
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
    for warning in warning_rows {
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
    response.next_cursor = (end < count || can_continue).then(|| {
        let fingerprint = projection.prefix[end];
        format!("{fingerprint:016x}{CURSOR_SEPARATOR}{end}")
    });
    Ok(response)
}

fn decimal_digits(value: usize) -> usize {
    value.checked_ilog10().map_or(1, |log| log as usize + 1)
}

fn is_listable(entry: &SkillCatalogEntry) -> bool {
    if entry.name.len() > MAX_LIST_RESPONSE_BYTES
        || SkillToolAuthority::from_authority(&entry.authority).is_none()
        || !is_bounded_handle(&entry.id.0, MAX_HANDLE_BYTES)
        || !is_bounded_handle(entry.main_prompt.as_str(), MAX_HANDLE_BYTES)
    {
        return false;
    }

    // A singleton must fit at the standard budget even with a full cursor and
    // diagnostics. Descriptions may be elided; opaque fields must remain intact.
    static MAX_ENVELOPE: std::sync::LazyLock<usize> = std::sync::LazyLock::new(|| {
        serialized_len(&ListResponse {
            skills: Vec::new(),
            warnings: Vec::new(),
            warnings_omitted: usize::MAX,
            next_cursor: Some(format!("ffffffffffffffff{CURSOR_SEPARATOR}{}", usize::MAX)),
            search_complete: Some(false),
            discovery_blocked: Some(true),
            discovery_incomplete: Some(true),
            entries_omitted: Some(usize::MAX),
        }).expect("list envelope must serialize")
    });
    let row = ListedSkill {
        authority: SkillToolAuthority::Orchestrator,
        package: &entry.id.0,
        name: &entry.name,
        description: Cow::Borrowed(""),
        main_resource: entry.main_prompt.as_str(),
    };
    serialized_len(&row).is_ok_and(|bytes| bytes <= MAX_LIST_RESPONSE_BYTES - *MAX_ENVELOPE)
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

