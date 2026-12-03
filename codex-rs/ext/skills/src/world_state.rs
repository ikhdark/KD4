use codex_extension_api::ContextualUserFragment;
use codex_extension_api::PreviousWorldStateSection;
use codex_extension_api::RenderedWorldStateFragment;
use codex_extension_api::WorldStateSectionContribution;
use codex_protocol::protocol::ENVIRONMENT_SKILLS_INSTRUCTIONS_CLOSE_TAG;
use codex_protocol::protocol::ENVIRONMENT_SKILLS_INSTRUCTIONS_OPEN_TAG;
use codex_protocol::protocol::SKILLS_INSTRUCTIONS_CLOSE_TAG;
use codex_protocol::protocol::SKILLS_INSTRUCTIONS_OPEN_TAG;
use serde_json::json;

use crate::catalog::SharedSkillCatalog;
use crate::render::available_skills_fragment;

pub(crate) const SKILLS_WORLD_STATE_ID: &str = "skills";
pub(crate) const SKILLS_DISCOVERY_WORLD_STATE_ID: &str = "skills_discovery";
pub(crate) const SKILLS_PARTIAL_WORLD_STATE_ID: &str = "skills_partial";
const INCOMPLETE_EXECUTOR_SKILLS_BODY: &str = "\n## Skills discovery update\nSelected-environment skill discovery is incomplete. Earlier accepted catalog entries are historical, not confirmed current; this observation does not establish that skills are absent. Any separately listed partial entries are not a complete inventory. Discover SKILL.md files under the selected capability roots with that environment's filesystem tools and read_file with environment_id if needed.\n";
const NO_EXECUTOR_SKILLS_BODY: &str =
    "\n## Skills update\nNo selected-environment skills are currently available.\n";
const HIDDEN_EXECUTOR_SKILLS_BODY: &str = "\n## Skills update\nSelected-environment skills are not listed automatically. Explicit skill mentions can still be resolved when available.\n";
const DEFERRED_EXECUTOR_SKILLS_BODY: &str = "\n## Skills update\nThe previous selected-environment skills catalog is no longer current. Its replacement listing was omitted due to context pressure. Discover SKILL.md files under the current selected capability roots with that environment's filesystem tools and read_file with environment_id if needed.\n";

pub(crate) fn executor_skills_world_state_sections(
    catalog: &SharedSkillCatalog,
    include_instructions: bool,
) -> Vec<WorldStateSectionContribution> {
    // The last accepted inventory remains historical when discovery could not
    // establish a replacement. Advisory warnings do not invalidate it.
    let incomplete = include_instructions && !catalog.is_complete();
    let mut sections = vec![if incomplete {
        WorldStateSectionContribution::unavailable(SKILLS_WORLD_STATE_ID)
    } else {
        executor_skills_world_state_section(catalog, include_instructions)
    }];
    let status = if incomplete {
        "incomplete"
    } else if include_instructions {
        "complete"
    } else {
        "hidden"
    };
    let status_body = if incomplete {
        INCOMPLETE_EXECUTOR_SKILLS_BODY
    } else if include_instructions {
        "\n## Skills discovery update\nSelected-environment skill discovery completed. The earlier incomplete-discovery notice and partial listing no longer apply; use the current skills listing.\n"
    } else {
        "\n## Skills discovery update\nThe earlier discovery notice and partial listing no longer apply. Selected-environment skills are not listed automatically; this does not disable them.\n"
    };
    let status_fragment = move || RenderedWorldStateFragment::new(
        "developer",
        ("<environment_skills_discovery>", "</environment_skills_discovery>"),
        status_body,
    );
    let discovery = WorldStateSectionContribution::new(
        SKILLS_DISCOVERY_WORLD_STATE_ID,
        json!({"status": status, "body": status_body}),
        move |previous| {
            let prior = match previous {
                PreviousWorldStateSection::Known(value) => value.get("status").and_then(serde_json::Value::as_str),
                PreviousWorldStateSection::Absent if !incomplete => return None,
                _ => return Some(status_fragment()),
            };
            (prior != Some(status) && (incomplete || prior == Some("incomplete")))
                .then(status_fragment)
        },
    ).with_budget_fallback(json!({"status": status, "body": status_body}), status_fragment());
    sections.push(if incomplete {
        discovery.with_retained_fragment_matcher(move |role, text| {
            role == "developer" && text.contains(status_body)
        })
    } else {
        discovery
    });
    sections.push(partial_skills_section(catalog, incomplete));
    sections
}

fn partial_skills_section(catalog: &SharedSkillCatalog, incomplete: bool) -> WorldStateSectionContribution {
    const MARKERS: (&str, &str) = ("<environment_skills_partial>", "</environment_skills_partial>");
    const PARTIAL_HEADER: &str =
        "\nKnown partial selected-environment skill catalog. This is not a complete inventory.\n";
    const DEFERRED_BODY: &str = "\nThis earlier partial skill listing is no longer current. Its replacement did not fit; discover skill files under the selected capability roots.\n";
    let body = incomplete.then(|| available_skills_fragment(catalog)).flatten()
        .map(|fragment| format!("{PARTIAL_HEADER}{}", fragment.body()));
    let retained = body.clone();
    let cleared_body = if incomplete {
        "\nNo partial skill entries were established for this observation. The earlier partial list is historical.\n"
    } else {
        "\nThe earlier partial skill list is no longer current; use the current skills discovery status.\n"
    };
    let mut section = WorldStateSectionContribution::new(
        SKILLS_PARTIAL_WORLD_STATE_ID,
        json!({"body": body}),
        move |previous| {
            match previous {
                PreviousWorldStateSection::Known(previous)
                    if previous.get("body").and_then(serde_json::Value::as_str) == body.as_deref()
                        && previous.get("deferred").and_then(serde_json::Value::as_bool) != Some(true) =>
                    return None,
                PreviousWorldStateSection::Absent if body.is_none() => return None,
                _ => {}
            }
            Some(RenderedWorldStateFragment::new(
                "developer", MARKERS, body.as_deref().unwrap_or(cleared_body),
            ))
        },
    );
    if let Some(retained) = retained {
        section = section
            .with_retained_fragment_matcher(move |role, text| {
                role == "developer" && (text.contains(&retained) || text.contains(DEFERRED_BODY))
            })
            .with_budget_fallback(
                json!({"deferred": true}),
                RenderedWorldStateFragment::new("developer", MARKERS, DEFERRED_BODY),
            );
    } else {
        section = section.with_budget_fallback(
            json!({"body": null}),
            RenderedWorldStateFragment::new("developer", MARKERS, cleared_body),
        );
    }
    section
}

pub(crate) fn executor_skills_world_state_section(
    catalog: &SharedSkillCatalog,
    include_instructions: bool,
) -> WorldStateSectionContribution {
    let body = if include_instructions {
        available_skills_fragment(catalog).map(|fragment| fragment.body().into_owned())
    } else {
        None
    };
    let hidden_only = include_instructions
        && body.is_none()
        && catalog.entries.iter().any(|entry| entry.enabled);
    let snapshot = json!({
        "body": body,
        "includeInstructions": include_instructions,
        "hiddenOnly": hidden_only,
    });
    let retained_body = body.clone();
    let fallback_snapshot = if body.is_some() {
        json!({"includeInstructions": include_instructions, "catalogDeferred": true})
    } else {
        snapshot.clone()
    };
    let fallback_body = if body.is_some() {
        DEFERRED_EXECUTOR_SKILLS_BODY
    } else if hidden_only || !include_instructions {
        HIDDEN_EXECUTOR_SKILLS_BODY
    } else {
        NO_EXECUTOR_SKILLS_BODY
    };

    let contribution =
        WorldStateSectionContribution::new(SKILLS_WORLD_STATE_ID, snapshot, move |previous| {
            let previous_is_absent = matches!(&previous, PreviousWorldStateSection::Absent);
            if let PreviousWorldStateSection::Known(previous) = &previous {
                let previous_body = previous.get("body").and_then(serde_json::Value::as_str);
                let previous_include_instructions = previous
                    .get("includeInstructions")
                    .and_then(serde_json::Value::as_bool);
                if previous_body == body.as_deref()
                    && previous_include_instructions == Some(include_instructions)
                    && previous.get("hiddenOnly").and_then(serde_json::Value::as_bool).unwrap_or(false)
                        == hidden_only
                    && previous
                        .get("catalogDeferred")
                        .and_then(serde_json::Value::as_bool)
                        != Some(true)
                {
                    return None;
                }
            }

            let body = match body.as_deref() {
                Some(body) => body,
                None if previous_is_absent => return None,
                None if hidden_only || !include_instructions => HIDDEN_EXECUTOR_SKILLS_BODY,
                None => NO_EXECUTOR_SKILLS_BODY,
            };
            Some(RenderedWorldStateFragment::new(
                "developer",
                (
                    ENVIRONMENT_SKILLS_INSTRUCTIONS_OPEN_TAG,
                    ENVIRONMENT_SKILLS_INSTRUCTIONS_CLOSE_TAG,
                ),
                body,
            ))
        })
        .with_budget_fallback(
            fallback_snapshot,
            RenderedWorldStateFragment::new(
                "developer",
                (
                    ENVIRONMENT_SKILLS_INSTRUCTIONS_OPEN_TAG,
                    ENVIRONMENT_SKILLS_INSTRUCTIONS_CLOSE_TAG,
                ),
                fallback_body,
            ),
        )
        .with_legacy_matcher(|role, text| {
            role == "developer"
                && ((text
                    .trim_start()
                    .starts_with(ENVIRONMENT_SKILLS_INSTRUCTIONS_OPEN_TAG)
                    && text
                        .trim_end()
                        .ends_with(ENVIRONMENT_SKILLS_INSTRUCTIONS_CLOSE_TAG))
                    || (text.trim_start().starts_with(SKILLS_INSTRUCTIONS_OPEN_TAG)
                        && text.trim_end().ends_with(SKILLS_INSTRUCTIONS_CLOSE_TAG)))
        });
    match retained_body {
        Some(body) => contribution.with_retained_fragment_matcher(move |role, text| {
            role == "developer"
                && (text.contains(body.as_str()) || text.contains(DEFERRED_EXECUTOR_SKILLS_BODY))
        }),
        None => contribution,
    }
}
