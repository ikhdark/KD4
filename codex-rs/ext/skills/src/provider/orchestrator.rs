use std::sync::Arc;
use std::time::Duration;

use codex_mcp::CODEX_APPS_MCP_SERVER_NAME;
use codex_mcp::McpResourcePage;
use codex_protocol::mcp::Resource;
use codex_protocol::mcp::ResourceContent;
use tokio::time::Instant;
use url::Url;

use crate::catalog::MAX_QUALIFIED_SKILL_NAME_CHARS;
use crate::catalog::SkillAuthority;
use crate::catalog::SkillCatalog;
use crate::catalog::SkillCatalogEntry;
use crate::catalog::SkillDiscoveryContinuation;
use crate::catalog::SkillPackageId;
use crate::catalog::SkillProviderError;
use crate::catalog::SkillProviderErrorKind;
use crate::catalog::SkillReadResult;
use crate::catalog::SkillResourceId;
use crate::catalog::SkillSourceKind;
use crate::provider::SkillListQuery;
use crate::provider::SkillProvider;
use crate::provider::SkillProviderFuture;
use crate::provider::SkillReadRequest;

const ORCHESTRATOR_SKILL_MIME_TYPE: &str = "mcp/skill";
const ORCHESTRATOR_SKILL_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);
const ORCHESTRATOR_SKILL_READ_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESOURCE_PAGES: usize = 10;
const MAX_RAW_RESOURCE_RECORDS: usize = 512;
const MAX_ORCHESTRATOR_SKILLS: usize = 100;
const MAX_NORMALIZATION_INPUT_BYTES: usize = 16 * 1024;
const MAX_SKILL_NAME_CHARS: usize = 64;
const MAX_SKILL_PACKAGE_URI_CHARS: usize = 1_024;
const MAX_SKILL_RESOURCE_URI_CHARS: usize = 2_048;
const MAX_SKILL_RESOURCE_CONTENT_BYTES: usize = 1024 * 1024;
const DISCOVERY_TIMEOUT_WARNING: &str =
    "Orchestrator skill discovery timed out; continue listing to retry.";
const SKIPPED_RESOURCE_WARNING_PREFIX: &str = "Skipped ";
const SKIPPED_RESOURCE_WARNING_SUFFIX: &str = " malformed orchestrator skill resources.";

/// Shared raw page retained while its unconsumed suffix belongs to a continuation.
#[derive(Clone)]
pub(crate) struct OrchestratorResourcePage(Arc<McpResourcePage>);

impl PartialEq for OrchestratorResourcePage {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for OrchestratorResourcePage {}

impl std::fmt::Debug for OrchestratorResourcePage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OrchestratorResourcePage")
            .field("resource_count", &self.0.resources.len())
            .finish_non_exhaustive()
    }
}

/// Discovers and reads skills owned by the orchestrator.
///
/// The provider uses session-scoped resources without exposing the transport or
/// resource server to callers that configure the skills extension.
#[derive(Clone, Debug, Default)]
pub struct OrchestratorSkillProvider;

impl OrchestratorSkillProvider {
    pub fn new() -> Self {
        Self
    }

    pub(crate) fn skipped_resource_warning(count: usize) -> String {
        format!("{SKIPPED_RESOURCE_WARNING_PREFIX}{count}{SKIPPED_RESOURCE_WARNING_SUFFIX}")
    }

    /// Identify this provider's malformed-record diagnostic in the shared warning list.
    pub(crate) fn skipped_resource_count(warning: &str) -> Option<usize> {
        warning
            .strip_prefix(SKIPPED_RESOURCE_WARNING_PREFIX)?
            .strip_suffix(SKIPPED_RESOURCE_WARNING_SUFFIX)?
            .parse()
            .ok()
            .filter(|count| *count > 0)
    }
}

async fn discover_catalog(query: SkillListQuery, deadline: Instant) -> SkillCatalog {
    let Some(client) = query.mcp_resources else {
        return SkillCatalog::default();
    };
    if !client.has_server(CODEX_APPS_MCP_SERVER_NAME).await {
        return SkillCatalog::default();
    }

    discover(query.continuation, deadline, |cursor| {
        client.list_resources(CODEX_APPS_MCP_SERVER_NAME, cursor)
    })
    .await
}

impl SkillProvider for OrchestratorSkillProvider {
    fn list(&self, query: SkillListQuery) -> SkillProviderFuture<'_, SkillCatalog> {
        Box::pin(async move {
            Ok(discover_catalog(
                query,
                Instant::now() + ORCHESTRATOR_SKILL_DISCOVERY_TIMEOUT,
            )
            .await)
        })
    }

    fn list_shared_until(
        &self,
        query: SkillListQuery,
        deadline: Instant,
    ) -> SkillProviderFuture<'_, Arc<SkillCatalog>> {
        Box::pin(async move { Ok(Arc::new(discover_catalog(query, deadline).await)) })
    }

    fn read(&self, request: SkillReadRequest) -> SkillProviderFuture<'_, SkillReadResult> {
        Box::pin(async move {
            if request.authority
                != SkillAuthority::new(SkillSourceKind::Orchestrator, CODEX_APPS_MCP_SERVER_NAME)
            {
                return Err(SkillProviderError::new(format!(
                    "orchestrator skill provider cannot read authority {}",
                    request.authority.id
                ))
                .with_kind(SkillProviderErrorKind::InvalidResource));
            }
            if !resource_belongs_to_package(&request.package.0, request.resource.as_str()) {
                return Err(SkillProviderError::new(
                    "orchestrator skill resource does not match its package",
                )
                .with_kind(SkillProviderErrorKind::InvalidResource));
            }

            let Some(client) = request.mcp_resources.as_ref() else {
                return Err(SkillProviderError::new(
                    "session MCP resource client is not configured",
                ));
            };
            let result = tokio::time::timeout(
                ORCHESTRATOR_SKILL_READ_TIMEOUT,
                client.read_resource(CODEX_APPS_MCP_SERVER_NAME, request.resource.as_str()),
            )
            .await
            .map_err(|_| {
                SkillProviderError::new(format!(
                    "orchestrator skill read timed out after {ORCHESTRATOR_SKILL_READ_TIMEOUT:?}"
                ))
                .with_kind(SkillProviderErrorKind::Timeout)
            })?
            .map_err(|err| {
                SkillProviderError::new(format!(
                    "failed to read orchestrator skill resource {}: {err:#}",
                    request.resource.as_str()
                ))
                .with_kind(SkillProviderErrorKind::Transport)
            })?;
            let contents = result
                .contents
                .into_iter()
                .find_map(|contents| match contents {
                    ResourceContent::Text { uri, text, .. } if uri == request.resource.as_str() => {
                        Some(text)
                    }
                    ResourceContent::Text { .. } | ResourceContent::Blob { .. } => None,
                });
            let Some(contents) = contents else {
                return Err(SkillProviderError::new(format!(
                    "orchestrator skill resource {} did not return matching text contents",
                    request.resource.as_str()
                ))
                .with_kind(SkillProviderErrorKind::InvalidResponse));
            };
            if contents.len() > MAX_SKILL_RESOURCE_CONTENT_BYTES {
                return Err(SkillProviderError::new(format!(
                    "orchestrator skill resource {} exceeds the {MAX_SKILL_RESOURCE_CONTENT_BYTES}-byte read limit",
                    request.resource.as_str()
                )).with_kind(SkillProviderErrorKind::OversizedContent));
            }

            Ok(SkillReadResult {
                resource: request.resource,
                contents,
            })
        })
    }
}

async fn discover<F, Fut, E>(
    continuation: Option<SkillDiscoveryContinuation>,
    discovery_deadline: Instant,
    mut list_page: F,
) -> SkillCatalog
where
    F: FnMut(Option<String>) -> Fut,
    Fut: std::future::Future<Output = Result<McpResourcePage, E>>,
{
    let mut catalog = SkillCatalog::default();
    let mut progress = continuation.unwrap_or_default();
    // Detect loops within one bounded attempt, not across explicit retries.
    // A provider can recover without changing its resource generation.
    if progress.blocked {
        progress.blocked = false;
        progress.seen_cursors.clear();
    }
    let mut pages_fetched = 0;
    let mut raw_resources_seen = 0;
    let mut skill_resources_seen = 0;
    let mut skipped_resources = 0;
    let has_more = 'discovery: loop {
        if Instant::now() >= discovery_deadline {
            catalog.warnings.push(DISCOVERY_TIMEOUT_WARNING.to_string());
            break true;
        }
        if progress.pending_page.is_none() {
            if pages_fetched == MAX_RESOURCE_PAGES
                || raw_resources_seen == MAX_RAW_RESOURCE_RECORDS
                || skill_resources_seen == MAX_ORCHESTRATOR_SKILLS
            {
                break true;
            }
            match tokio::time::timeout_at(discovery_deadline, list_page(progress.cursor.clone()))
                .await
            {
                Ok(Ok(page)) => {
                    pages_fetched += 1;
                    progress.pending_page = Some(OrchestratorResourcePage(Arc::new(page)));
                }
                Ok(Err(_)) => {
                    catalog.warnings.push(
                        "Orchestrator skill discovery is unavailable; continue listing to retry."
                            .to_string(),
                    );
                    break true;
                }
                Err(_) => {
                    catalog.warnings.push(DISCOVERY_TIMEOUT_WARNING.to_string());
                    break true;
                }
            }
        }

        let Some(OrchestratorResourcePage(page)) = progress.pending_page.as_ref() else {
            unreachable!("set after successful fetch");
        };
        while let Some(resource) = page.resources.get(progress.resource_offset) {
            if Instant::now() >= discovery_deadline {
                catalog.warnings.push(DISCOVERY_TIMEOUT_WARNING.to_string());
                break 'discovery true;
            }
            if raw_resources_seen == MAX_RAW_RESOURCE_RECORDS {
                break 'discovery true;
            }
            let is_skill = resource.mime_type.as_deref() == Some(ORCHESTRATOR_SKILL_MIME_TYPE);
            if is_skill && skill_resources_seen == MAX_ORCHESTRATOR_SKILLS {
                break 'discovery true;
            }
            progress.resource_offset += 1;
            raw_resources_seen += 1;

            if is_skill {
                skill_resources_seen += 1;
                match catalog_entry_from_resource(resource) {
                    Some(entry) => catalog.push_entry(entry),
                    None => skipped_resources += 1,
                }
            }
        }

        let Some(next_cursor) = page.next_cursor.clone() else {
            break false;
        };
        progress.pending_page = None;
        progress.resource_offset = 0;
        if !progress.seen_cursors.insert(next_cursor.clone()) {
            catalog.warnings.push("Orchestrator skill pagination repeated a cursor; discovery cannot advance on this provider response.".to_string());
            progress.blocked = true;
            break true;
        }
        progress.cursor = Some(next_cursor);
    };
    if has_more {
        catalog.continuation = Some(progress);
    }
    if catalog.continuation.as_ref().is_some_and(|continuation| continuation.blocked) {
        catalog.warnings.push("Orchestrator skill discovery stopped on repeated pagination. Known skills remain available; follow skills.list next_cursor to retry.".to_string());
    } else if catalog.continuation.is_some() {
        catalog.warnings.push("Orchestrator skill discovery is incomplete. Follow skills.list next_cursor to continue discovery.".to_string());
    }
    if skipped_resources > 0 {
        catalog.discovery_incomplete = true;
        catalog
            .warnings
            .push(OrchestratorSkillProvider::skipped_resource_warning(skipped_resources));
    }

    catalog
}

fn catalog_entry_from_resource(resource: &Resource) -> Option<SkillCatalogEntry> {
    let uri = validated_skill_uri(resource.uri.as_str(), MAX_SKILL_PACKAGE_URI_CHARS)?;
    let meta = resource.meta.as_ref()?.as_object()?;
    let skill_name = normalized_label(meta.get("skill_name")?.as_str()?, MAX_SKILL_NAME_CHARS)?;
    let name = if meta.get("source").and_then(|value| value.as_str()) == Some("user") {
        skill_name
    } else {
        let plugin_name =
            normalized_label(meta.get("plugin_name")?.as_str()?, MAX_SKILL_NAME_CHARS)?;
        let qualified_name = format!("{plugin_name}:{skill_name}");
        (qualified_name.len() <= MAX_QUALIFIED_SKILL_NAME_CHARS
            || qualified_name
                .chars()
                .nth(MAX_QUALIFIED_SKILL_NAME_CHARS)
                .is_none())
        .then_some(qualified_name)?
    };
    let description = normalized_description(resource.description.as_deref().unwrap_or_default())?;
    let main_prompt = main_prompt_uri(uri);

    let mut entry = SkillCatalogEntry::new(
        SkillPackageId(uri.to_string()),
        SkillAuthority::new(SkillSourceKind::Orchestrator, CODEX_APPS_MCP_SERVER_NAME),
        name,
        description,
        SkillResourceId::new(main_prompt),
    )
    .with_display_path(uri);
    if meta.get("allow_implicit_invocation").and_then(serde_json::Value::as_bool) == Some(false) {
        entry = entry.hidden_from_prompt();
    }
    Some(entry)
}

fn validated_skill_uri(uri: &str, max_chars: usize) -> Option<&str> {
    validated_skill_url(uri, max_chars).map(|_| uri)
}

fn validated_skill_url(uri: &str, max_chars: usize) -> Option<Url> {
    if uri.chars().nth(max_chars).is_some()
        || uri
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || matches!(ch, '<' | '>'))
    {
        return None;
    }

    let url = Url::parse(uri).ok()?;
    let path_is_valid = url.path_segments().is_some_and(|segments| {
        let segments = segments.collect::<Vec<_>>();
        !segments.is_empty() && segments.iter().all(|segment| !segment.is_empty())
    });
    (url.scheme() == "skill"
        && url.as_str() == uri
        && url.host_str().is_some_and(|host| !host.is_empty())
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && path_is_valid)
        .then_some(url)
}

fn resource_belongs_to_package(package: &str, resource: &str) -> bool {
    let Some(package) = validated_skill_url(package, MAX_SKILL_PACKAGE_URI_CHARS) else {
        return false;
    };
    let Some(resource) = validated_skill_url(resource, MAX_SKILL_RESOURCE_URI_CHARS) else {
        return false;
    };

    let Some(package_segments) = package.path_segments() else {
        return false;
    };
    let Some(resource_segments) = resource.path_segments() else {
        return false;
    };
    let package_segments = package_segments.collect::<Vec<_>>();
    let resource_segments = resource_segments.collect::<Vec<_>>();

    package.scheme() == resource.scheme()
        && package.host_str() == resource.host_str()
        && resource_segments.len() > package_segments.len()
        && resource_segments.starts_with(&package_segments)
}

fn normalized_label(value: &str, max_chars: usize) -> Option<String> {
    let value = normalized_single_line(value, max_chars)?;
    let invalid = value.is_empty() || value.chars().any(|ch| matches!(ch, '&' | '<' | '>'));
    (!invalid).then_some(value)
}

fn normalized_description(value: &str) -> Option<String> {
    // Bound both input scanned and output allocated. Keep the raw text: the
    // catalog renderer escapes it once at the XML boundary, while skills.list
    // returns and searches it as JSON text.
    let raw_end = value.floor_char_boundary(MAX_NORMALIZATION_INPUT_BYTES);
    let mut output = String::new();
    let mut pending_space = false;
    let mut count = 0;
    for ch in value[..raw_end].chars() {
        if ch.is_whitespace() {
            pending_space = !output.is_empty();
            continue;
        }
        if ch.is_control() {
            return None;
        }
        let added = 1 + usize::from(pending_space);
        if count + added > 1_021 {
            output.push_str("...");
            return Some(output);
        }
        if pending_space {
            output.push(' ');
            pending_space = false;
        }
        output.push(ch);
        count += added;
    }
    if raw_end < value.len() {
        output.push_str("...");
    }
    Some(output)
}

fn normalized_single_line(value: &str, max_chars: usize) -> Option<String> {
    // Labels are selection identities; never admit a prefix as a different name.
    if value.len() > MAX_NORMALIZATION_INPUT_BYTES {
        return None;
    }
    let mut output = String::new();
    let mut pending_space = false;
    let mut count = 0;
    for ch in value.chars() {
        if ch.is_whitespace() {
            pending_space = !output.is_empty();
            continue;
        }
        if ch.is_control() {
            return None;
        }
        count += 1 + usize::from(pending_space);
        if count > max_chars {
            return None;
        }
        if pending_space {
            output.push(' ');
            pending_space = false;
        }
        output.push(ch);
    }
    Some(output)
}

fn main_prompt_uri(package_uri: &str) -> String {
    format!("{}/SKILL.md", package_uri.trim_end_matches('/'))
}
