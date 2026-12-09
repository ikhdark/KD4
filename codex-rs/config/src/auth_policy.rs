/// Authentication restrictions supplied by locally managed requirements.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedAuthPolicy {
    pub allow_chatgpt_login: bool,
    pub allowed_chatgpt_workspaces: Option<Vec<String>>,
}

impl Default for ManagedAuthPolicy {
    fn default() -> Self {
        Self {
            allow_chatgpt_login: true,
            allowed_chatgpt_workspaces: None,
        }
    }
}

impl ManagedAuthPolicy {
    pub fn allows_chatgpt_login(&self, forced_workspaces: Option<&[String]>) -> bool {
        self.allow_chatgpt_login && self.has_eligible_chatgpt_workspace(forced_workspaces)
    }

    fn has_eligible_chatgpt_workspace(&self, forced_workspaces: Option<&[String]>) -> bool {
        match (
            forced_workspaces,
            self.allowed_chatgpt_workspaces.as_deref(),
        ) {
            (Some(forced), Some(allowed)) => {
                forced.iter().any(|workspace| allowed.contains(workspace))
            }
            (Some(workspaces), None) | (None, Some(workspaces)) => !workspaces.is_empty(),
            (None, None) => true,
        }
    }

    pub fn effective_chatgpt_workspaces(
        &self,
        forced_workspaces: Option<&[String]>,
    ) -> Option<Vec<String>> {
        match (
            forced_workspaces,
            self.allowed_chatgpt_workspaces.as_deref(),
        ) {
            (Some(forced), Some(allowed)) => Some(
                forced
                    .iter()
                    .filter(|workspace| allowed.contains(workspace))
                    .cloned()
                    .collect(),
            ),
            (Some(forced), None) => Some(forced.to_vec()),
            (None, Some(allowed)) => Some(allowed.to_vec()),
            (None, None) => None,
        }
    }
}
