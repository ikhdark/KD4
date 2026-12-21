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
                cargo_target_dir,
                os,
                filesystem,
            } => EnvironmentsSnapshot {
                cwd: Some(cwd.as_path().to_string_lossy().into_owned()),
                status: EnvironmentStatus::Available,
                shell: Some(shell),
                cargo_target_dir,
                os: Some(os),
                filesystem: Some(filesystem),
                relative_cwd: false,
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

    /// Keep the native cwd in the snapshot for comparisons and replay. Only
    /// the model-facing view of a bound workspace uses the tool-relative alias.
    pub fn with_relative_cwd(mut self) -> Self {
        self.snapshot.relative_cwd = self.snapshot.status == EnvironmentStatus::Available;
        self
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
            && (!text.contains("  <status>available</status>")
                || text.contains("  <CARGO_TARGET_DIR>") || text.contains("  <CARGO_TARGET_DIR state=\"unset\" />"))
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
        let cwd = if self.snapshot.relative_cwd {
            Some(".")
        } else {
            self.snapshot.cwd.as_deref()
        };
        push_optional_element(&mut rendered, "cwd", cwd);
        push_optional_element(&mut rendered, "os", self.snapshot.os.as_deref());
        push_optional_element(&mut rendered, "status", Some(self.snapshot.status.as_str()));
        push_optional_element(&mut rendered, "shell", self.snapshot.shell.as_deref());
        if self.snapshot.status == EnvironmentStatus::Available
            && self.snapshot.cargo_target_dir.is_none()
        {
            rendered.push_str("  <CARGO_TARGET_DIR state=\"unset\" />\n");
        } else {
            push_optional_element(
                &mut rendered,
                "CARGO_TARGET_DIR",
                self.snapshot.cargo_target_dir.as_deref(),
            );
        }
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
        codex_context_fragments::user_context::ENVIRONMENT_TIME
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
        cargo_target_dir: Option<String>,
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    relative_cwd: bool,
    filesystem: Option<Arc<str>>,
    shell: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cargo_target_dir: Option<String>,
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
