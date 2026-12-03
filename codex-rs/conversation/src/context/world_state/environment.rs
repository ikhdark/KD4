use super::PreviousSectionState;
use super::WorldStateSection;
use crate::context::ContextualUserFragment;
use crate::context::environment_context::FileSystemContext;
use crate::context::environment_context::push_xml_escaped_attribute;
use crate::context::environment_context::push_xml_escaped_text;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::OnceLock;

/// Environment values visible to the model.
#[derive(Clone, Debug, Default)]
pub struct EnvironmentsState {
    environments: BTreeMap<String, EnvironmentState>,
    primary_environment_id: Option<String>,
    filesystem: Option<FileSystemContext>,
    filesystem_xml: OnceLock<Option<Arc<str>>>,
    comparison: Arc<OnceLock<Option<serde_json::Value>>>,
}

impl EnvironmentsState {
    pub fn from_inputs(
        environments: BTreeMap<String, EnvironmentState>,
        primary_environment_id: Option<String>,
        filesystem: Option<FileSystemContext>,
    ) -> Self {
        Self {
            environments,
            primary_environment_id,
            filesystem,
            filesystem_xml: OnceLock::new(),
            comparison: Arc::default(),
        }
    }

    /// Reuse the policy owner's immutable XML for repeated views of a turn.
    pub fn from_rendered_filesystem(
        environments: BTreeMap<String, EnvironmentState>,
        primary_environment_id: Option<String>,
        filesystem: Option<Arc<str>>,
    ) -> Self {
        Self {
            environments,
            primary_environment_id,
            filesystem: None,
            filesystem_xml: OnceLock::from(filesystem),
            comparison: Arc::default(),
        }
    }

    fn filesystem_xml(&self) -> Option<Arc<str>> {
        self.filesystem_xml
            .get_or_init(|| {
                self.filesystem.as_ref().map(|filesystem| Arc::from(filesystem.render()))
            })
            .clone()
    }

    fn rendered_full(&self) -> RenderedEnvironments {
        RenderedEnvironments {
            primary_environment_id: self.primary_environment_id.clone(),
            updates: self
                .environments
                .iter()
                .map(|(id, environment)| {
                    (
                        id.clone(),
                        EnvironmentUpdate::Current(environment.clone(), false),
                    )
                })
                .collect(),
            legacy_single: is_legacy_single(&self.environments),
            replace_all: false,
            filesystem: self.filesystem_xml(),
            clears_legacy_subagents: false,
        }
    }
}

impl WorldStateSection for EnvironmentsState {
    const ID: &'static str = "environments";
    type Snapshot = EnvironmentsSnapshot;

    fn matches_legacy_fragment(role: &str, text: &str) -> bool {
        role == "user" && Self::matches_text(text)
    }

    fn required() -> bool {
        true
    }

    fn records_delivery() -> bool {
        true
    }

    fn needs_full_history_retraction(&self, items: &[codex_protocol::models::ResponseItem]) -> bool {
        super::retained_texts(items, "user")
            .rfind(|text| Self::matches_legacy_fragment("user", text))
            .is_some_and(|text| {
                // A complete empty replacement already withdrew prior facts.
                !self.environments.is_empty()
                    || self.filesystem_xml().is_some()
                    || self.primary_environment_id.is_some()
                    || !text.contains("Unlisted environments are unavailable; omitted environment fields are unspecified.")
                    || text.contains("<cwd>")
                    || text.contains("<filesystem>")
                    || text.contains("<primary_environment_id>")
            })
    }

    fn reuse_serialized_snapshot(&self, previous: &serde_json::Value) -> bool {
        let current = self.comparison.get_or_init(|| {
            let snapshot = EnvironmentsSnapshot { filesystem: None, ..WorldStateSection::snapshot(self) };
            super::serialize_snapshot::<Self>(snapshot)
        });
        let (Some(current), Some(previous)) =
            (current.as_ref().and_then(serde_json::Value::as_object), previous.as_object())
        else {
            return false;
        };
        previous.len() == current.len() + 1
            && previous.contains_key("_retained_delivery")
            && current.iter().all(|(key, value)| {
                if key == "filesystem" {
                    match self.filesystem_xml().as_deref() {
                        Some(xml) => previous.get(key).and_then(serde_json::Value::as_str) == Some(xml),
                        None => previous.get(key).is_some_and(serde_json::Value::is_null),
                    }
                } else {
                    previous.get(key) == Some(value)
                }
            })
    }

    fn accepts_recorded_delivery(text: &str) -> bool {
        // Supersede older replacements that could clear standalone subagents
        // or omit a status even if the underlying execution facts are unchanged.
        !text.lines().nth(1).is_some_and(|line| {
            line.starts_with("  This environment context replaces ")
                && line != ENVIRONMENT_REPLACEMENT.trim_end()
        })
    }

    fn snapshot(&self) -> Self::Snapshot {
        EnvironmentsSnapshot {
            primary_environment_id: self.primary_environment_id.clone(),
            environments: self
                .environments
                .iter()
                .map(|(id, environment)| {
                    (
                        id.clone(),
                        EnvironmentSnapshot {
                            owner_id: visible_owner_id(environment.owner_id.as_deref())
                                .map(str::to_owned),
                            cwd: environment.cwd.inferred_native_path_string(),
                            status: environment.status,
                            shell: environment.shell.clone(),
                            os: environment.os.clone(),
                        },
                    )
                })
                .collect(),
            filesystem: self.filesystem_xml(),
            subagents: None,
        }
    }

    fn render_diff(
        &self,
        previous: PreviousSectionState<'_, Self::Snapshot>,
    ) -> Option<Box<dyn ContextualUserFragment>> {
        self.render_with_snapshot(previous, &super::RetainedSectionContext::default())
            .1
            .into_iter()
            .next()
    }

    fn render_with_snapshot(
        &self,
        previous: PreviousSectionState<'_, Self::Snapshot>,
        _retained: &super::RetainedSectionContext,
    ) -> (Self::Snapshot, Vec<Box<dyn ContextualUserFragment>>) {
        let current = self.snapshot();
        let empty = EnvironmentsSnapshot::default();
        let replace_all = matches!(previous, PreviousSectionState::Unknown);
        let replace_visible_context = !matches!(previous, PreviousSectionState::Absent);
        let previous = match previous {
            PreviousSectionState::Known(previous) => previous,
            PreviousSectionState::Absent | PreviousSectionState::Unknown => &empty,
        };
        let filesystem_changed = current.filesystem != previous.filesystem;
        let clears_legacy_subagents = replace_all || previous.subagents.is_some();
        let mut updates =
            self.environments
                .iter()
                .filter(|(id, _)| {
                    let environment = &current.environments[*id];
                    previous
                        .environments
                        .get(*id)
                        .is_none_or(|previous| !environment.has_same_diff_value(previous))
                })
                .map(|(id, environment)| {
                    let mut environment = environment.clone();
                    if environment.shell.is_none()
                        && previous
                            .environments
                            .get(id)
                            .is_some_and(|previous| previous.shell.is_some())
                    {
                        environment.shell = Some("unknown".to_string());
                    }
                    if environment.os.is_none()
                        && previous
                            .environments
                            .get(id)
                            .is_some_and(|previous| previous.os.is_some())
                    {
                        environment.os = Some("unknown".to_string());
                    }
                    (
                        id.clone(),
                        EnvironmentUpdate::Current(environment, replace_visible_context),
                    )
                })
                .collect::<BTreeMap<_, _>>();
        updates.extend(
            previous
                .environments
                .keys()
                .filter(|id| !self.environments.contains_key(*id))
                .map(|id| (id.clone(), EnvironmentUpdate::Unavailable)),
        );
        let legacy_single = is_legacy_single(&self.environments)
            && updates
                .values()
                .all(|update| matches!(update, EnvironmentUpdate::Current(..)));
        let fragment = (!updates.is_empty()
            || filesystem_changed
            || clears_legacy_subagents
            || current.primary_environment_id != previous.primary_environment_id)
            .then(|| {
                // Stable-context projection replaces the previous environment
                // block. Include unchanged current fields as well as removals.
                for (id, environment) in &self.environments {
                    updates
                        .entry(id.clone())
                        .or_insert_with(|| {
                            EnvironmentUpdate::Current(environment.clone(), replace_visible_context)
                        });
                }
                Box::new(RenderedEnvironments {
                    primary_environment_id: current.primary_environment_id.clone(),
                    updates,
                    legacy_single,
                    // This block contains all current facts. Make omission semantics explicit
                    // so its delivery remains sufficient if an earlier clearing delta is lost.
                    replace_all: replace_visible_context,
                    filesystem: changed_value(
                        &current.filesystem,
                        &previous.filesystem,
                        "<filesystem status=\"unspecified\" />",
                    ),
                    clears_legacy_subagents,
                }) as Box<dyn ContextualUserFragment>
            });
        (current, fragment.into_iter().collect())
    }
}

impl ContextualUserFragment for EnvironmentsState {
    fn role(&self) -> &'static str {
        "user"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        environment_context_markers()
    }

    fn body(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Owned(self.rendered_full().body().into_owned())
    }
}

const ENVIRONMENT_REPLACEMENT: &str = "  This environment context replaces previously provided execution-environment facts, not the date, timezone, or standalone subagent list. Unlisted environments are unavailable; omitted environment fields are unspecified. Status is explicit for each listed current environment.\n";

struct RenderedEnvironments {
    primary_environment_id: Option<String>,
    updates: BTreeMap<String, EnvironmentUpdate>,
    legacy_single: bool,
    replace_all: bool,
    filesystem: Option<Arc<str>>,
    clears_legacy_subagents: bool,
}

enum EnvironmentUpdate {
    Current(EnvironmentState, bool),
    Unavailable,
}

impl ContextualUserFragment for RenderedEnvironments {
    fn role(&self) -> &'static str {
        "user"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        environment_context_markers()
    }

    fn body(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Owned({
            let mut rendered = "\n".to_string();
            if self.replace_all {
                rendered.push_str(ENVIRONMENT_REPLACEMENT);
            }
            if !self.legacy_single {
                push_optional_element(
                    &mut rendered,
                    "primary_environment_id",
                    self.primary_environment_id.as_deref(),
                );
            }
            if self.legacy_single {
                if let Some(EnvironmentUpdate::Current(environment, report_available)) =
                    self.updates.values().next()
                {
                    push_environment_values(&mut rendered, environment, "  ", *report_available);
                }
            } else if !self.updates.is_empty() {
                rendered.push_str("  <environments>\n");
                for (id, update) in &self.updates {
                    match update {
                        EnvironmentUpdate::Current(environment, report_available) => {
                            rendered.push_str("    <environment id=\"");
                            push_xml_escaped_attribute(&mut rendered, id);
                            rendered.push('"');
                            rendered.push_str(">\n");
                            push_environment_values(
                                &mut rendered,
                                environment,
                                "      ",
                                *report_available,
                            );
                            rendered.push_str("    </environment>\n");
                        }
                        EnvironmentUpdate::Unavailable => {
                            rendered.push_str("    <environment id=\"");
                            push_xml_escaped_attribute(&mut rendered, id);
                            rendered.push_str("\" status=\"unavailable\" />\n");
                        }
                    }
                }
                rendered.push_str("  </environments>\n");
            }
            if let Some(filesystem) = &self.filesystem {
                rendered.push_str("  ");
                rendered.push_str(filesystem);
                rendered.push('\n');
            }
            if self.clears_legacy_subagents {
                rendered.push_str(
                    "  This clears only subagent lists formerly embedded in environment context.\n  <subagents>\n    none\n  </subagents>\n",
                );
            }
            rendered
        })
    }
}

/// The host clock is observed at turn creation. Keep it independent from
/// execution-environment facts, which can also change within a turn.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct EnvironmentTimeState {
    current_date: Option<String>,
    timezone: Option<String>,
}

impl EnvironmentTimeState {
    pub const REMOVED: &'static str = "<environment_time state=\"removed\" />";

    pub fn new(current_date: Option<String>, timezone: Option<String>) -> Self {
        Self {
            current_date,
            timezone,
        }
    }
}

impl WorldStateSection for EnvironmentTimeState {
    const ID: &'static str = "environment_time";
    type Snapshot = Self;

    fn matches_legacy_fragment(role: &str, text: &str) -> bool {
        role == "user" && Self::matches_text(text)
    }

    fn required() -> bool {
        true
    }

    fn records_delivery() -> bool {
        true
    }

    fn snapshot(&self) -> Self::Snapshot {
        self.clone()
    }

    fn render_diff(
        &self,
        previous: PreviousSectionState<'_, Self::Snapshot>,
    ) -> Option<Box<dyn ContextualUserFragment>> {
        if matches!(previous, PreviousSectionState::Known(previous) if previous == self) {
            return None;
        }
        Some(Box::new(self.clone()))
    }
}

impl ContextualUserFragment for EnvironmentTimeState {
    fn role(&self) -> &'static str {
        "user"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        ("<environment_time>", "</environment_time>")
    }

    fn body(&self) -> std::borrow::Cow<'_, str> {
        let mut rendered =
            "\n  This replaces any earlier environment date and timezone.\n".to_string();
        push_optional_element(
            &mut rendered,
            "current_date",
            Some(self.current_date.as_deref().unwrap_or("unknown")),
        );
        push_optional_element(
            &mut rendered,
            "timezone",
            Some(self.timezone.as_deref().unwrap_or("unknown")),
        );
        std::borrow::Cow::Owned(rendered)
    }
}

fn changed_value(
    current: &Option<Arc<str>>,
    previous: &Option<Arc<str>>,
    cleared: &str,
) -> Option<Arc<str>> {
    current
        .clone()
        .or_else(|| previous.as_ref().map(|_| Arc::from(cleared)))
}

fn push_environment_values(
    rendered: &mut String,
    environment: &EnvironmentState,
    indent: &str,
    report_available: bool,
) {
    rendered.push_str(indent);
    rendered.push_str("<cwd>");
    push_xml_escaped_text(rendered, &environment.cwd.inferred_native_path_string());
    rendered.push_str("</cwd>\n");
    push_optional_element(
        rendered,
        "owner_id",
        visible_owner_id(environment.owner_id.as_deref()),
    );
    if let Some(os) = &environment.os {
        rendered.push_str(indent);
        rendered.push_str("<os>");
        push_xml_escaped_text(rendered, os);
        rendered.push_str("</os>\n");
    }
    if environment.status == EnvironmentStatus::Starting {
        rendered.push_str(indent);
        rendered.push_str("<status>starting</status>\n");
    } else if environment.status == EnvironmentStatus::Failed {
        rendered.push_str(indent);
        rendered.push_str("<status>failed</status>\n");
    } else if report_available {
        rendered.push_str(indent);
        rendered.push_str("<status>available</status>\n");
    }
    if let Some(shell) = &environment.shell {
        rendered.push_str(indent);
        rendered.push_str("<shell>");
        push_xml_escaped_text(rendered, shell);
        rendered.push_str("</shell>\n");
    }
}

// The local approval-scope ID is process metadata; remote owner incarnations
// are visible execution facts and must still trigger updates.
fn visible_owner_id(owner_id: Option<&str>) -> Option<&str> {
    owner_id.filter(|owner| !owner.ends_with(":local"))
}

fn push_optional_element(rendered: &mut String, name: &str, value: Option<&str>) {
    let Some(value) = value else {
        return;
    };
    rendered.push_str("  <");
    rendered.push_str(name);
    rendered.push('>');
    push_xml_escaped_text(rendered, value);
    rendered.push_str("</");
    rendered.push_str(name);
    rendered.push_str(">\n");
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvironmentState {
    pub owner_id: Option<String>,
    pub cwd: PathUri,
    pub status: EnvironmentStatus,
    pub shell: Option<String>,
    pub os: Option<String>,
}

#[derive(Default, Deserialize, Serialize)]
pub struct EnvironmentsSnapshot {
    environments: BTreeMap<String, EnvironmentSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    primary_environment_id: Option<String>,
    filesystem: Option<Arc<str>>,
    // Read older rollouts to explicitly clear embedded lists. New snapshots never set this.
    subagents: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct EnvironmentSnapshot {
    #[serde(default)]
    owner_id: Option<String>,
    cwd: String,
    status: EnvironmentStatus,
    shell: Option<String>,
    #[serde(default)]
    os: Option<String>,
}

impl EnvironmentSnapshot {
    fn has_same_diff_value(&self, other: &Self) -> bool {
        self.cwd == other.cwd
            // Older rollouts store the invisible local approval-scope ID.
            && visible_owner_id(self.owner_id.as_deref())
                == visible_owner_id(other.owner_id.as_deref())
            && self.status == other.status
            && self.shell == other.shell
            && self.os == other.os
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvironmentStatus {
    Starting,
    Available,
    Failed,
}

fn is_legacy_single(environments: &BTreeMap<String, EnvironmentState>) -> bool {
    // The legacy layout implies the reserved built-in local environment.
    // A sole nonlocal execution target still needs its selectable ID.
    environments.len() == 1
        && environments
            .get("local")
            .is_some_and(|environment| environment.status == EnvironmentStatus::Available)
}

fn environment_context_markers() -> (&'static str, &'static str) {
    (
        codex_protocol::protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
        codex_protocol::protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG,
    )
}




