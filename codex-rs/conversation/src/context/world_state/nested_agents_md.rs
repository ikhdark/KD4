//! The nested AGENTS.md section: instructions of directories below the ones that the session's instructions cover.

use std::collections::BTreeMap;
use std::collections::HashSet;

use codex_protocol::models::ResponseItem;
use serde::Deserialize;
use serde::Serialize;

use super::PreviousSectionState;
use super::RetainedSectionContext;
use super::WorldStateSection;
use super::retained_delivery::delivery_digest;
use super::retained_delivery::retained_texts;
use crate::context::ContextualUserFragment;
use crate::context::InternalContextSource;
use crate::context::InternalModelContextFragment;
use crate::context::UserInstructions;

/// Hidden context, not the repository slot: the root AGENTS.md section takes
/// every bare instruction body in history for its own delivery.
const SOURCE: &str = "nested_agents_md";
const OPEN: &str = "<codex_internal_context source=\"nested_agents_md\">";
const SCOPE_BEFORE_DIRECTORY: &str = "These AGENTS.md instructions apply to files under ";
const SCOPE_AFTER_DIRECTORY: &str = ". They add to the AGENTS.md instructions given for the directories above it and win where the two conflict. They replace any given for this directory earlier.";
const WITHDRAWN_BEFORE_DIRECTORY: &str = "The AGENTS.md instructions given for ";
const WITHDRAWN_AFTER_DIRECTORY: &str = " no longer apply.";
const EDITED_BEFORE_DELIVERY: &str = "You edited these files before you were given the nested AGENTS.md instructions above. Check the edits against them and correct what does not comply:";
const LOOKUP_TIMEOUT: &str = concat!(
    "Nested project instruction lookup timed out. ",
    "Earlier nested guidance may be stale or incomplete. ",
    "Recover applicable instructions before affected work.",
);
const LOOKUP_RESUMED: &str = concat!(
    "Nested project instruction lookup finished after a timeout. ",
    "Any reported gaps still apply.",
);
const MAX_LISTED_EDITS: usize = 8;

/// The instructions of one directory, rendered with their source path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NestedAgentsMdDocument {
    pub directory: String,
    pub text: String,
}

/// Nested instructions in effect. Ancestors come before their descendants.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NestedAgentsMdState {
    pub documents: Vec<NestedAgentsMdDocument>,
    /// Directories that are still looked up. Only one of these without a
    /// document has lost its instructions; any other was merely let go.
    pub tracked: Vec<String>,
    /// Files edited before the directories' documents could be given.
    pub edited: Vec<String>,
    /// Names files given earlier that a new context does not repeat.
    pub omission_notice: Option<String>,
    /// A timeout can precede the first known directory.
    pub refresh_timed_out: bool,
}

/// Digest of the text given for each directory.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct NestedAgentsMdSnapshot {
    documents: BTreeMap<String, String>,
    #[serde(default)]
    refresh_timed_out: bool,
}

impl NestedAgentsMdState {
    pub fn is_empty(&self) -> bool {
        !self.refresh_timed_out && self.documents.is_empty() && self.tracked.is_empty()
    }

    /// A completed lookup may have found no nested documents at all.
    pub fn pending_timeout(snapshot: &serde_json::Value) -> bool {
        snapshot.get("refresh_timed_out").and_then(serde_json::Value::as_bool) == Some(true)
    }

    /// Whether `text` is a delivery of this section. Compaction drops these:
    /// the section gives what still applies again.
    pub fn is_delivery_text(text: &str) -> bool {
        text.starts_with(OPEN)
    }

    /// The directories whose instructions a persisted snapshot says were given.
    pub fn given_directories(snapshot: &serde_json::Value) -> Vec<String> {
        NestedAgentsMdSnapshot::deserialize(snapshot)
            .map(|snapshot| snapshot.documents.into_keys().collect())
            .unwrap_or_default()
    }
}

fn fragment(body: String) -> Box<dyn ContextualUserFragment> {
    Box::new(InternalModelContextFragment::new(
        InternalContextSource::from_static(SOURCE),
        body,
    ))
}

fn timeout_fragment() -> Box<dyn ContextualUserFragment> {
    fragment(crate::instruction_snapshot::instruction_recovery(LOOKUP_TIMEOUT))
}

fn document_fragment(document: &NestedAgentsMdDocument) -> Box<dyn ContextualUserFragment> {
    let instructions = UserInstructions {
        directory: Some(document.directory.clone()),
        text: document.text.clone(),
    }
    .render();
    fragment(format!(
        "{SCOPE_BEFORE_DIRECTORY}{}{SCOPE_AFTER_DIRECTORY}\n\n{instructions}",
        document.directory
    ))
}

fn edited_fragment(edited: &[String]) -> Box<dyn ContextualUserFragment> {
    let mut body = EDITED_BEFORE_DELIVERY.to_string();
    for path in edited.iter().take(MAX_LISTED_EDITS) {
        body.push_str("\n- ");
        body.push_str(path);
    }
    if edited.len() > MAX_LISTED_EDITS {
        body.push_str(&format!("\n- and {} more", edited.len() - MAX_LISTED_EDITS));
    }
    fragment(body)
}

impl WorldStateSection for NestedAgentsMdState {
    const ID: &'static str = "nested_agents_md";
    type Snapshot = NestedAgentsMdSnapshot;

    fn snapshot(&self) -> Self::Snapshot {
        NestedAgentsMdSnapshot {
            refresh_timed_out: self.refresh_timed_out,
            documents: self
                .documents
                .iter()
                .map(|document| {
                    let text = document_fragment(document).render();
                    (document.directory.clone(), delivery_digest(&text))
                })
                .collect(),
        }
    }

    fn required() -> bool {
        true
    }

    // A text that history lost must be given again, whatever removed it.
    fn retained_state_supported(previous: &Self::Snapshot, items: &[ResponseItem]) -> bool {
        if previous.documents.is_empty() && !previous.refresh_timed_out {
            return true;
        }
        let retained = retained_texts(items, "user")
            .filter(|text| Self::is_delivery_text(text))
            .map(delivery_digest)
            .collect::<HashSet<_>>();
        previous.documents.values().all(|digest| retained.contains(digest))
            && (!previous.refresh_timed_out
                || retained.contains(&delivery_digest(&timeout_fragment().render())))
    }

    fn render_with_snapshot(
        &self,
        previous: PreviousSectionState<'_, Self::Snapshot>,
        _retained: &RetainedSectionContext,
    ) -> (Self::Snapshot, Vec<Box<dyn ContextualUserFragment>>) {
        let current = self.snapshot();
        let previous = match previous {
            PreviousSectionState::Known(previous) => Some(previous),
            PreviousSectionState::Absent | PreviousSectionState::Unknown => None,
        };
        let given = |directory: &String| {
            previous.and_then(|previous| previous.documents.get(directory))
        };
        let mut fragments = self
            .documents
            .iter()
            .filter(|document| {
                given(&document.directory) != current.documents.get(&document.directory)
            })
            .map(document_fragment)
            .collect::<Vec<_>>();
        if previous.is_none()
            && let Some(notice) = &self.omission_notice
        {
            fragments.push(fragment(notice.clone()));
        }
        if !fragments.is_empty() && !self.edited.is_empty() {
            fragments.push(edited_fragment(&self.edited));
        }
        fragments.extend(
            self.tracked
                .iter()
                .filter(|directory| {
                    given(directory).is_some() && !current.documents.contains_key(*directory)
                })
                .map(|directory| {
                    fragment(format!(
                        "{WITHDRAWN_BEFORE_DIRECTORY}{directory}{WITHDRAWN_AFTER_DIRECTORY}"
                    ))
                }),
        );
        let was_timed_out = previous.is_some_and(|state| state.refresh_timed_out);
        if current.refresh_timed_out != was_timed_out {
            fragments.push(if current.refresh_timed_out {
                timeout_fragment()
            } else {
                fragment(LOOKUP_RESUMED.to_owned())
            });
        }
        (current, fragments)
    }
}