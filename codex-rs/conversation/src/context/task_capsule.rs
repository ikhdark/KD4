use super::ContextualUserFragment;

/// The contract of a typed child: its only bootstrap at launch, and later what an amendment added.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskCapsuleFragment {
    canonical_payload: String,
}

impl TaskCapsuleFragment {
    pub fn new(canonical_payload: String) -> Self {
        Self { canonical_payload }
    }
}

impl ContextualUserFragment for TaskCapsuleFragment {
    fn role(&self) -> &'static str {
        "user"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn body(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(&self.canonical_payload)
    }

    fn type_markers() -> (&'static str, &'static str) {
        codex_context_fragments::user_context::TASK_CAPSULE
    }
}

