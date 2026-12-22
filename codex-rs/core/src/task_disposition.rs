//! Keep host-authored settlement pairs consistent without narrowing the open wire format.
use codex_protocol::protocol::TurnTaskDisposition;

#[derive(Clone, Copy)]
pub(crate) enum TaskSettlement {
    HandoffWithGaps,
    ChecklistOnly,
    Unverified,
    RequiredOperationBlocked,
    MissingPrerequisite,
    UnresolvedObligations,
}

impl TaskSettlement {
    fn labels(self) -> (&'static str, &'static str) {
        match self {
            Self::HandoffWithGaps => ("incomplete", "handoff_with_gaps"),
            Self::ChecklistOnly => ("checklist_settled", "handoff_checklist_only"),
            Self::Unverified => ("acceptance_unproven", "handoff_unverified"),
            Self::RequiredOperationBlocked => ("incomplete", "blocked_required_operation"),
            Self::MissingPrerequisite => ("incomplete", "blocked_missing_prerequisite"),
            Self::UnresolvedObligations => ("incomplete", "stopped_with_unresolved_obligations"),
        }
    }

    pub(crate) fn request_state(self) -> &'static str {
        self.labels().0
    }

    pub(crate) fn disposition(self, authority: &str) -> TurnTaskDisposition {
        let (state, action) = self.labels();
        TurnTaskDisposition {
            schema_version: 1,
            plan_revision: None,
            input_revision: None,
            mutation_revision: 0,
            request_state: state.into(),
            artifact_state: "semantic_acceptance_unverified".into(),
            terminal_action: action.into(),
            unmet_obligations: Vec::new(),
            evidence_refs: Vec::new(),
            authority: authority.into(),
        }
    }

    pub(crate) fn apply(self, disposition: &mut TurnTaskDisposition) {
        let (state, action) = self.labels();
        state.clone_into(&mut disposition.request_state);
        action.clone_into(&mut disposition.terminal_action);
    }

    pub(crate) fn record<'a>(
        self,
        slot: &'a mut Option<TurnTaskDisposition>,
        authority: &str,
    ) -> &'a mut TurnTaskDisposition {
        match slot {
            Some(existing) => {
                self.apply(existing);
                existing
            }
            None => slot.insert(self.disposition(authority)),
        }
    }

    pub(crate) fn matches_action(self, disposition: &TurnTaskDisposition) -> bool {
        disposition.terminal_action == self.labels().1
    }
}
