mod prompts;
mod selection;

use std::collections::HashMap;
use std::collections::HashSet;

use crate::SkillLoadOutcome;
use crate::SkillMetadata;
use crate::skill_catalog_id;
pub use crate::tool_mentions::*;
use codex_analytics::AnalyticsEventsClient;
use codex_analytics::InvocationType;
use codex_analytics::SkillInvocation;
use codex_analytics::TrackEventsContext;
use codex_context_fragments::ModelContextBudget;
use codex_exec_server::LOCAL_FS;
use codex_otel::SessionTelemetry;
use codex_protocol::protocol::SkillScope;
use codex_utils_path_uri::PathUri;
use futures::StreamExt;
use futures::stream::FuturesUnordered;

pub use prompts::InjectedHostSkillPrompts;
pub use prompts::SkillInjection;
pub use prompts::SkillInstructionRevision;
use prompts::revision_source_id;
pub use selection::UnresolvedSkillSelections;
pub use selection::collect_explicit_skill_mentions;
pub use selection::host_skill_paths_match;

#[derive(Debug, Default)]
pub struct SkillInjections {
    pub items: Vec<SkillInjection>,
    pub warnings: Vec<String>,
}

/// Read-only skill resolution result. Observability is applied separately so a
/// pending-turn plan may be rebuilt without duplicating metrics or analytics.
#[derive(Debug, Default)]
pub struct PlannedSkillInjections {
    pub injections: SkillInjections,
    pub invocations: Vec<SkillInvocation>,
    pub metrics: Vec<SkillInjectionMetric>,
    // Extension-owned bodies can inform dependency/connector attribution, but
    // must not be stamped or delivered again through the legacy prompt path.
    owner_delivered: HashSet<usize>,
}

impl PlannedSkillInjections {
    pub fn legacy_delivery_items(&self) -> impl Iterator<Item = &SkillInjection> {
        self.injections
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| (!self.owner_delivered.contains(&index)).then_some(item))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillInjectionMetric {
    pub skill_name: String,
    pub status: &'static str,
}

#[tracing::instrument(
    level = "trace",
    skip_all,
    fields(mentioned_skill_count = mentioned_skills.len())
)]
pub async fn build_skill_injections(
    mentioned_skills: &[SkillMetadata],
    loaded_skills: Option<&SkillLoadOutcome>,
    otel: Option<&SessionTelemetry>,
    analytics_client: &AnalyticsEventsClient,
    tracking: TrackEventsContext,
) -> SkillInjections {
    let plan = plan_skill_injections(mentioned_skills, loaded_skills).await;
    apply_skill_injection_observability(&plan, otel, analytics_client, tracking);
    plan.injections
}

/// Resolve and read skill bodies without emitting warnings, metrics, or analytics.
pub async fn plan_skill_injections(
    mentioned_skills: &[SkillMetadata],
    loaded_skills: Option<&SkillLoadOutcome>,
) -> PlannedSkillInjections {
    plan_skill_injections_with_resolved(mentioned_skills, loaded_skills, None).await
}

pub async fn plan_skill_injections_with_resolved(
    mentioned_skills: &[SkillMetadata],
    loaded_skills: Option<&SkillLoadOutcome>,
    resolved: Option<&InjectedHostSkillPrompts>,
) -> PlannedSkillInjections {
    if mentioned_skills.is_empty() {
        return PlannedSkillInjections::default();
    }

    let mut plan = PlannedSkillInjections {
        injections: SkillInjections {
            items: Vec::with_capacity(mentioned_skills.len()),
            warnings: Vec::new(),
        },
        invocations: Vec::new(),
        metrics: Vec::with_capacity(mentioned_skills.len()),
        owner_delivered: HashSet::new(),
    };

    // Even a single source that exceeds the entire legacy context contribution
    // could not be delivered intact. Keep that ceiling for each read, and cap
    // retained raw bodies independently of the final XML/envelope budget.
    let body_limit = ModelContextBudget::default().remaining_bytes();
    let mut available = body_limit;
    let read = |index: usize| async move {
        let skill = &mentioned_skills[index];
        let id = skill_catalog_id(skill);
        let mut owner_delivered = false;
        let mut complete = true;
        let contents = if let Some(resolved) = resolved {
            owner_delivered = resolved.suppresses_skill(&id, skill);
            match resolved.resolved.get(&id) {
                Some(resolution) => {
                    if let Some(fragment) = &resolution.fragment {
                        owner_delivered = true;
                        complete = fragment.revision.is_some();
                    }
                    match &resolution.body {
                        Ok(body) if body.len() > body_limit => Err(format!(
                            "skill exceeds the {body_limit} byte instruction limit"
                        )),
                        result => result.clone(),
                    }
                }
                None => Err("Selected host skill was not admitted by its owner".to_string()),
            }
        } else if let Some(outcome) = loaded_skills {
            // The prefix contract drops at most three trailing bytes of a
            // split UTF-8 scalar. With four lookahead bytes, every truncated
            // result is still larger than the limit and cannot claim revision
            // authority. The outcome retains the discovery sandbox and lease.
            outcome
                .read_skill_text_prefix(skill, body_limit + 4)
                .await
                .map_err(|error| error.to_string())
                .and_then(|body| {
                    if body.len() > body_limit {
                        Err(format!("skill exceeds the {body_limit} byte instruction limit"))
                    } else {
                        Ok(body)
                    }
                })
        } else {
            read_skill_without_outcome(skill, body_limit).await
        };
        (index, contents, owner_delivered, complete)
    };

    // Completion frees I/O slots immediately while priority order still governs
    // result assembly and byte admission. Limit both reorder bytes and entries
    // (including empty/error results); four in-flight reads are bounded separately.
    const CONCURRENT_READS: usize = 4;
    const REORDER_WINDOW: usize = CONCURRENT_READS * 2;
    let mut in_flight = FuturesUnordered::new();
    let mut completed = HashMap::new();
    let mut completed_bytes = 0;
    let mut next_read = 0;
    let mut next_emit = 0;
    loop {
        while next_read < mentioned_skills.len()
            && next_read - next_emit < REORDER_WINDOW
            && in_flight.len() < CONCURRENT_READS
            && completed_bytes < body_limit
        {
            in_flight.push(read(next_read));
            next_read += 1;
        }
        let Some((index, contents, owner_delivered, complete)) = in_flight.next().await else {
            break;
        };
        completed_bytes += contents.as_ref().map_or(0, String::len);
        completed.insert(index, (contents, owner_delivered, complete));

        while let Some((contents, owner_delivered, complete)) = completed.remove(&next_emit) {
            completed_bytes -= contents.as_ref().map_or(0, String::len);
            let skill = &mentioned_skills[next_emit];
            next_emit += 1;
            let contents = contents.and_then(|body| {
                available = available.checked_sub(body.len()).ok_or_else(|| {
                    format!("selected skills exceed the {body_limit} byte aggregate instruction limit")
                })?;
                Ok(body)
            });
            match contents {
                Ok(contents) => {
                    plan.metrics.push(SkillInjectionMetric {
                        skill_name: skill.name.clone(),
                        status: "ok",
                    });
                    plan.invocations.push(SkillInvocation {
                        skill_name: skill.name.clone(),
                        skill_scope: skill.scope,
                        skill_path: skill.path_to_skills_md.to_path_buf(),
                        plugin_id: skill.plugin_id.clone(),
                        invocation_type: InvocationType::Explicit,
                    });
                    if owner_delivered {
                        plan.owner_delivered.insert(plan.injections.items.len());
                    }
                    plan.injections.items.push(SkillInjection {
                        source_id: complete.then(|| revision_source_id(skill)),
                        name: skill.name.clone(),
                        path: skill.path_to_skills_md.to_string_lossy().into_owned(),
                        contents,
                        scope: skill.scope,
                    });
                }
                Err(err) => {
                    plan.metrics.push(SkillInjectionMetric {
                        skill_name: skill.name.clone(),
                        status: "error",
                    });
                    plan.injections.warnings.push(format!(
                        "Failed to load skill {name} at {path}: {err}",
                        name = skill.name,
                        path = skill.path_to_skills_md.display(),
                    ));
                }
            }
        }
    }

    plan
}

async fn read_skill_without_outcome(
    skill: &SkillMetadata,
    max_bytes: usize,
) -> Result<String, String> {
    if skill.scope == SkillScope::Repo || skill.plugin_id.is_some() {
        return Err(
            "repository or plugin skill requires its loading outcome and read authority".to_string(),
        );
    }
    let fs = skill
        .source
        .as_ref()
        .map_or(LOCAL_FS.as_ref(), |source| source.file_system.0.as_ref());
    let path = PathUri::from_abs_path(&skill.path_to_skills_md);
    let bytes = fs
        .read_file_bounded(&path, max_bytes, /*sandbox*/ None)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| {
            format!("skill exceeds the {max_bytes} byte read limit or changed while being read")
        })?;
    String::from_utf8(bytes).map_err(|_| "skill is not UTF-8 text".to_string())
}

/// Apply the observability portion of a previously resolved skill plan exactly once.
pub fn apply_skill_injection_observability(
    plan: &PlannedSkillInjections,
    otel: Option<&SessionTelemetry>,
    analytics_client: &AnalyticsEventsClient,
    tracking: TrackEventsContext,
) {
    if let Some(otel) = otel {
        for metric in &plan.metrics {
            emit_skill_injected_metric(otel, &metric.skill_name, metric.status);
        }
    }
    analytics_client.track_skill_invocations(tracking, plan.invocations.clone());
}

fn emit_skill_injected_metric(otel: &SessionTelemetry, skill_name: &str, status: &str) {
    otel.counter(
        "codex.skill.injected",
        /*inc*/ 1,
        &[("status", status), ("skill", skill_name)],
    );
}
