use std::sync::Arc;

use codex_core_skills::loader::EnvironmentSkillMetadata;
use codex_core_skills::loader::load_environment_skills_from_root;
use codex_exec_server::EnvironmentManager;
use codex_exec_server::LOCAL_ENVIRONMENT_ID;
use codex_protocol::protocol::Product;
use codex_utils_path_uri::PathConvention;

use crate::catalog::SkillAuthority;
use crate::catalog::SkillCatalog;
use crate::catalog::SkillCatalogEntry;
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
use crate::provider::local_sandbox_for;

/// Discovers and reads skills through the filesystem owned by an execution environment.
#[derive(Clone, Debug)]
pub struct ExecutorSkillProvider {
    environment_manager: Arc<EnvironmentManager>,
    restriction_product: Option<Product>,
}

impl ExecutorSkillProvider {
    pub fn new_with_restriction_product(
        environment_manager: Arc<EnvironmentManager>,
        restriction_product: Option<Product>,
    ) -> Self {
        Self {
            environment_manager,
            restriction_product,
        }
    }
}

impl SkillProvider for ExecutorSkillProvider {
    fn list(&self, query: SkillListQuery) -> SkillProviderFuture<'_, SkillCatalog> {
        Box::pin(async move {
            let mut catalog = SkillCatalog::default();
            for selected_root in query.executor_roots {
                let binding = query
                    .bound_executor_roots
                    .iter()
                    .find(|bound| bound.selected_root() == &selected_root)
                    .cloned();
                let selected_root_id = selected_root.id;
                let path = codex_utils_path_uri::PathUri::from_abs_path(&selected_root.path);
                let environment_id = LOCAL_ENVIRONMENT_ID;
                let authority =
                    SkillAuthority::new(SkillSourceKind::Executor, selected_root_id.clone());
                let Some(environment) = binding
                    .as_ref()
                    .map(|root| Arc::clone(root.environment()))
                    .or_else(|| {
                        query
                            .bound_executor_roots
                            .is_empty()
                            .then(|| self.environment_manager.environment())
                    })
                else {
                    return Err(SkillProviderError::new(format!(
                        "Selected capability root `{selected_root_id}` references unavailable environment `{environment_id}`."
                    )));
                };
                // Discovery runs under the turn's current filesystem permissions, never
                // with ambient executor access. Without them the root is refused.
                let Some(sandbox) = local_sandbox_for(
                    query.local_file_system_sandbox.as_ref(),
                    environment_id,
                ) else {
                    return Err(SkillProviderError::new(format!(
                        "Selected capability root `{selected_root_id}` has no current filesystem permissions for environment `{environment_id}`."
                    )));
                };
                let file_system = environment.get_filesystem();
                let outcome = load_environment_skills_from_root(
                    file_system.as_ref(),
                    &path,
                    self.restriction_product,
                    Some(sandbox),
                )
                .await;
                catalog.discovery_incomplete |= outcome.discovery_incomplete;
                catalog.warnings.extend(outcome.warnings);
                catalog.extend_entries(outcome.skills.iter().map(|skill| {
                    catalog_entry_from_skill(
                        skill,
                        authority.clone(),
                        &selected_root_id,
                        environment_id,
                        binding.clone(),
                        Arc::clone(&environment),
                    )
                }));
            }

            Ok(catalog)
        })
    }

    fn read(&self, request: SkillReadRequest) -> SkillProviderFuture<'_, SkillReadResult> {
        Box::pin(async move {
            if request.authority.kind != SkillSourceKind::Executor
                || request.resource.executor_authority_id() != Some(request.authority.id.as_str())
            {
                return Err(SkillProviderError::new(
                    "executor skill resource does not belong to the requested authority",
                )
                .with_kind(SkillProviderErrorKind::InvalidResource));
            }
            if request.package.0 != request.resource.as_str() {
                return Err(SkillProviderError::new(
                    "executor skill resource does not match its package",
                ));
            }
            let Some((environment_id, resource_path)) = request.resource.environment_path() else {
                return Err(SkillProviderError::new(
                    "executor skill resource is not bound to an environment",
                ));
            };
            if environment_id != LOCAL_ENVIRONMENT_ID {
                return Err(SkillProviderError::new(format!(
                    "executor skill resource references unavailable environment `{environment_id}`"
                ))
                .with_kind(SkillProviderErrorKind::InvalidResource));
            }
            let Some(environment) = request.resource.executor_environment() else {
                return Err(SkillProviderError::new(format!(
                    "executor skill resource references unavailable environment `{environment_id}`"
                )));
            };
            // A cached catalog entry never authorizes the read: it runs under the
            // requesting turn's current filesystem permissions or is refused.
            let Some(sandbox) = local_sandbox_for(
                request.local_file_system_sandbox.as_ref(),
                environment_id,
            ) else {
                return Err(SkillProviderError::new(format!(
                    "executor skill resource {} has no current filesystem permissions for environment `{environment_id}`",
                    request.resource.as_str()
                )));
            };
            let file_system = environment.get_filesystem();
            let contents = match request.max_text_bytes {
                Some(max_bytes) => {
                    file_system
                        .read_file_text_prefix(resource_path, max_bytes, Some(sandbox))
                        .await
                }
                None => file_system.read_file_text(resource_path, Some(sandbox)).await,
            }
            .map_err(|err| {
                SkillProviderError::new(format!(
                    "failed to read executor skill resource {}: {err}",
                    request.resource.as_str()
                ))
            })?;

            Ok(SkillReadResult {
                resource: request.resource,
                contents,
            })
        })
    }
}

fn catalog_entry_from_skill(
    skill: &EnvironmentSkillMetadata,
    authority: SkillAuthority,
    selected_root_id: &str,
    environment_id: &str,
    binding: Option<codex_exec_server::ResolvedSelectedCapabilityRoot>,
    environment: Arc<codex_exec_server::Environment>,
) -> SkillCatalogEntry {
    let skill_path = skill.path_to_skills_md.inferred_native_path_string();
    let normalized_path = match skill.path_to_skills_md.infer_path_convention() {
        Some(PathConvention::Windows) => skill_path.replace('\\', "/"),
        Some(PathConvention::Posix) | None => skill_path,
    };
    let display_path = format!(
        "skill://{selected_root_id}/{}",
        normalized_path.trim_start_matches('/')
    );
    let entry = SkillCatalogEntry::new(
        SkillPackageId(display_path.clone()),
        authority,
        skill.name.clone(),
        skill.description.clone(),
        SkillResourceId::environment(
            display_path.clone(),
            environment_id,
            skill.path_to_skills_md.clone(),
        )
        .with_executor_owner(selected_root_id.to_owned(), binding, environment),
    )
    .with_short_description(skill.short_description.clone())
    .with_display_path(display_path)
    .with_dependencies(skill.dependencies.clone());

    if skill.allows_implicit_invocation() {
        entry
    } else {
        entry.hidden_from_prompt()
    }
}
