use super::PreviousSectionState;
use super::WorldStateSection;
use crate::context::ContextualUserFragment;
use crate::context::environment_context::push_xml_escaped_text;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde::Deserialize;
use serde::Serialize;
use std::sync::Arc;
use std::sync::OnceLock;

/// The single native execution environment visible to the model.
#[derive(Clone, Debug, Default)]
pub struct EnvironmentsState {
    snapshot: EnvironmentsSnapshot,
    comparison: Arc<OnceLock<Option<serde_json::Value>>>,
}

impl EnvironmentsState {
    pub fn new(environment: EnvironmentState) -> Self {
        let snapshot = match environment {
            EnvironmentState::Available {
                cwd,
                shell,
                os,
                filesystem,
            } => EnvironmentsSnapshot {
                cwd: Some(cwd.as_path().to_string_lossy().into_owned()),
                status: EnvironmentStatus::Available,
                shell: Some(shell),
                os: Some(os),
                filesystem: Some(filesystem),
            },
            EnvironmentState::Starting(cwd) => EnvironmentsSnapshot {
                cwd: Some(cwd.as_path().to_string_lossy().into_owned()),
                status: EnvironmentStatus::Starting,
                ..EnvironmentsSnapshot::default()
            },
            EnvironmentState::Failed(cwd) => EnvironmentsSnapshot {
                cwd: Some(cwd.as_path().to_string_lossy().into_owned()),
                status: EnvironmentStatus::Failed,
                ..EnvironmentsSnapshot::default()
            },
            EnvironmentState::Unavailable => EnvironmentsSnapshot::default(),
        };
        Self {
            snapshot,
            comparison: Arc::default(),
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

    fn reuse_serialized_snapshot(&self, previous: &serde_json::Value) -> bool {
        let current = self.comparison.get_or_init(|| {
            super::serialize_snapshot::<Self>(EnvironmentsSnapshot {
                filesystem: None,
                ..self.snapshot.clone()
            })
        });
        let (Some(current), Some(previous)) = (
            current.as_ref().and_then(serde_json::Value::as_object),
            previous.as_object(),
        ) else {
            return false;
        };
        let filesystem = self.snapshot.filesystem.as_deref();
        let filesystem_matches = match (filesystem, previous.get("filesystem")) {
            (Some(current), Some(serde_json::Value::String(previous))) => current == previous,
            (None, None) => true,
            _ => false,
        };
        filesystem_matches
            && previous.len() == current.len() + 1 + usize::from(filesystem.is_some())
            && previous.contains_key("_retained_delivery")
            && current.iter().all(|(key, value)| previous.get(key) == Some(value))
    }

    fn accepts_recorded_delivery(text: &str) -> bool {
        // Reissue a complete local observation if the delivered fragment used an
        // earlier contract, even when the current cwd and permissions match it.
        text.lines()
            .nth(1)
            .is_some_and(|line| line == ENVIRONMENT_REPLACEMENT)
    }

    fn snapshot(&self) -> Self::Snapshot {
        self.snapshot.clone()
    }

    fn render_diff(
        &self,
        previous: PreviousSectionState<'_, Self::Snapshot>,
    ) -> Option<Box<dyn ContextualUserFragment>> {
        if matches!(previous, PreviousSectionState::Known(previous) if previous == &self.snapshot) {
            return None;
        }
        Some(Box::new(self.clone()))
    }
}

const ENVIRONMENT_REPLACEMENT: &str = "  This local environment context replaces earlier execution-environment facts and any subagent lists embedded in them. It does not replace the date, timezone, or standalone subagent list. Omitted environment fields are unspecified.";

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
        let mut rendered = "\n".to_string();
        rendered.push_str(ENVIRONMENT_REPLACEMENT);
        rendered.push('\n');
        push_optional_element(&mut rendered, "cwd", self.snapshot.cwd.as_deref());
        push_optional_element(&mut rendered, "os", self.snapshot.os.as_deref());
        push_optional_element(&mut rendered, "status", Some(self.snapshot.status.as_str()));
        push_optional_element(&mut rendered, "shell", self.snapshot.shell.as_deref());
        rendered.push_str("  ");
        rendered.push_str(
            self.snapshot
                .filesystem
                .as_deref()
                .unwrap_or("<filesystem status=\"unspecified\" />"),
        );
        rendered.push('\n');
        std::borrow::Cow::Owned(rendered)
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

#[derive(Clone, Debug)]
pub enum EnvironmentState {
    Available {
        cwd: AbsolutePathBuf,
        shell: String,
        os: String,
        filesystem: Arc<str>,
    },
    Starting(AbsolutePathBuf),
    Failed(AbsolutePathBuf),
    Unavailable,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct EnvironmentsSnapshot {
    status: EnvironmentStatus,
    cwd: Option<String>,
    filesystem: Option<Arc<str>>,
    shell: Option<String>,
    os: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvironmentStatus {
    Starting,
    Available,
    Failed,
    #[default]
    Unavailable,
}

impl EnvironmentStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Available => "available",
            Self::Failed => "failed",
            Self::Unavailable => "unavailable",
        }
    }
}

fn environment_context_markers() -> (&'static str, &'static str) {
    (
        codex_protocol::protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
        codex_protocol::protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::world_state::WorldState;

    const FIRST: &str = "<filesystem>first</filesystem>";
    const SECOND: &str = "<filesystem>second</filesystem>";

    fn world(filesystem: Option<&str>, count: usize) -> WorldState {
        let mut world = WorldState::default();
        let environments = (0..count)
            .map(|i| {
                (
                    format!("worker-{i:03}"),
                    EnvironmentState {
                        owner_id: Some("test:local".into()),
                        cwd: PathUri::parse("file:///C:/workspace").unwrap(),
                        status: EnvironmentStatus::Available,
                        shell: Some("pwsh".into()),
                        os: Some("windows".into()),
                    },
                )
            })
            .collect();
        world.add_section(EnvironmentsState::from_rendered_filesystem(
            environments,
            None,
            filesystem.map(Arc::from),
        ));
        world
    }

    #[test]
    fn retained_environment_filesystem_transitions() {
        for (before, after) in [
            (None, None),
            (None, Some(FIRST)),
            (Some(FIRST), Some(FIRST)),
            (Some(FIRST), None),
            (Some(FIRST), Some(SECOND)),
        ] {
            let (initial, snapshot) = world(before, 1).render_history_diff_with_snapshot(None, &[]);
            assert_eq!(initial.len(), 1);
            let history = vec![initial.into_iter().next().unwrap().into_boxed_response_item()];
            let before_entry = snapshot.section("environments").unwrap();
            assert!(before_entry["_retained_delivery"].is_string());
            let (fragments, next) =
                world(after, 1).render_history_diff_with_snapshot(Some(&snapshot), &history);
            let next_entry = next.section("environments").unwrap();
            assert_eq!(
                next_entry.get("filesystem").and_then(serde_json::Value::as_str),
                after,
                "{before:?} -> {after:?}"
            );
            if before == after {
                assert!(fragments.is_empty());
                assert!(std::ptr::eq(before_entry, next_entry), "{before:?} -> {after:?}");
            } else {
                assert_eq!(fragments.len(), 1);
                assert!(fragments[0].render().contains(
                    after.unwrap_or("<filesystem status=\"unspecified\" />"),
                ));
            }
        }
    }

    #[test]
    fn malformed_or_missing_delivery_never_reuses_filesystem_snapshot() {
        let state = world(Some(FIRST), 1);
        let (fragments, snapshot) = state.render_history_diff_with_snapshot(None, &[]);
        let items = fragments.into_iter().map(|fragment| fragment.into_boxed_response_item()).collect::<Vec<_>>();
        let mut malformed = snapshot.clone().into_value();
        malformed["environments"]["filesystem"] = serde_json::Value::Bool(true);
        let malformed: super::super::WorldStateSnapshot = serde_json::from_value(malformed).unwrap();
        let (repaired, _) = state.render_history_diff_with_snapshot(Some(&malformed), &items);
        assert_eq!(repaired.len(), 1);
        assert!(repaired[0].render().contains(FIRST));
        let (replayed, _) = state.render_history_diff_with_snapshot(Some(&snapshot), &[]);
        assert_eq!(replayed.len(), 1);
        assert!(replayed[0].render().contains(FIRST));
    }

    #[test]
    fn retained_environment_replaces_removed_workers() {
        let (first, snapshot) = world(Some(FIRST), 100).render_history_diff_with_snapshot(None, &[]);
        let history = first.into_iter().map(|part| part.into_boxed_response_item()).collect::<Vec<_>>();
        for count in [1, 0] {
            let (next, accepted) =
                world(Some(FIRST), count).render_history_diff_with_snapshot(Some(&snapshot), &history);
            assert_eq!(next.len(), 1);
            let text = next[0].render();
            assert!(text.contains("Unlisted environments are unavailable"));
            assert!(!text.contains("worker-099"));
            assert_eq!(text.contains("worker-000"), count != 0);
            assert!(text.contains(FIRST));
            assert_eq!(accepted.section("environments").unwrap()["environments"].as_object().unwrap().len(), count);
        }
    }
}
