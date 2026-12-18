use std::sync::Arc;

use codex_utils_path_uri::PathUri;
use sha2::Digest;
use sha2::Sha256;

use super::AGENTS_MD_SEPARATOR;
use super::InstructionProvenance;
use super::LoadedAgentsMd;
use super::RepositoryStableContextBundle;
use super::project_instruction_source_header;
use crate::context::UserInstructions as ContextUserInstructions;

fn stable_context_identity_from_structure(
    structure: [u8; 32],
    rendered_hash: [u8; 32],
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"codex.repository-context-identity.v1");
    hasher.update(structure);
    hasher.update(rendered_hash);
    hasher.finalize().into()
}

struct RenderedStableContext {
    text: String,
    rendered_hash: [u8; 32],
    user_instructions_hash: Option<[u8; 32]>,
    entry_hashes: Vec<[u8; 32]>,
}

struct StableContextRenderer {
    text: String,
    hasher: Sha256,
    user_instructions_hash: Option<[u8; 32]>,
    entry_hashes: Vec<[u8; 32]>,
}

impl StableContextRenderer {
    fn new(entry_capacity: usize) -> Self {
        Self {
            text: String::new(),
            hasher: Sha256::new(),
            user_instructions_hash: None,
            entry_hashes: Vec::with_capacity(entry_capacity),
        }
    }

    fn push_str(&mut self, value: &str) {
        self.text.push_str(value);
        self.hasher.update(value.as_bytes());
    }

    fn push_user_instructions(&mut self, value: &str) {
        self.user_instructions_hash = Some(Sha256::digest(value.as_bytes()).into());
        self.push_str(value);
    }

    fn push_entry(&mut self, value: &str) {
        self.entry_hashes
            .push(Sha256::digest(value.as_bytes()).into());
        self.push_str(value);
    }

    fn finish(self) -> RenderedStableContext {
        RenderedStableContext {
            text: self.text,
            rendered_hash: self.hasher.finalize().into(),
            user_instructions_hash: self.user_instructions_hash,
            entry_hashes: self.entry_hashes,
        }
    }
}

impl LoadedAgentsMd {
    /// Returns the concatenated model-visible instruction text.
    pub fn text(&self) -> String {
        self.render_stable_context().text
    }

    /// Versioned identity for repository instructions used by model-input
    /// projection. This includes scope and ordered provenance so a move or
    /// environment change remains semantic even when rendered bytes match.
    pub(crate) fn stable_context_bundle(
        &self,
        active_cwd: &PathUri,
    ) -> RepositoryStableContextBundle {
        let rendered = self.render_stable_context();
        let structure = self.stable_context_structure_key_with_body_hashes(
            active_cwd,
            rendered.user_instructions_hash.as_ref(),
            &rendered.entry_hashes,
        );
        let identity = stable_context_identity_from_structure(structure, rendered.rendered_hash);
        let rendered: Arc<str> = rendered.text.into();
        RepositoryStableContextBundle {
            identity,
            rendered,
            reused: false,
            semantic_replacement: false,
            source_snapshot: None,
        }
    }

    fn stable_context_structure_key_with_body_hashes(
        &self,
        active_cwd: &PathUri,
        user_instructions_hash: Option<&[u8; 32]>,
        entry_hashes: &[[u8; 32]],
    ) -> [u8; 32] {
        fn update_part(hasher: &mut Sha256, value: &[u8]) {
            hasher.update((value.len() as u64).to_be_bytes());
            hasher.update(value);
        }

        let mut hasher = Sha256::new();
        hasher.update(b"codex.repository-context-structure.v1");
        hasher.update([u8::from(self.environment_labels_required)]);
        update_part(
            &mut hasher,
            active_cwd.inferred_native_path_string().as_bytes(),
        );
        if let Some(instructions) = &self.user_instructions {
            update_part(&mut hasher, b"user");
            update_part(
                &mut hasher,
                PathUri::from_abs_path(&instructions.source)
                    .inferred_native_path_string()
                    .as_bytes(),
            );
            let body_hash = user_instructions_hash
                .copied()
                .unwrap_or_else(|| Sha256::digest(instructions.text.as_bytes()).into());
            update_part(&mut hasher, &body_hash);
        }
        for (entry, entry_hash) in self.entries.iter().zip(entry_hashes) {
            match &entry.provenance {
                InstructionProvenance::Project {
                    source_path,
                    environment_id,
                    cwd,
                } => {
                    update_part(&mut hasher, b"project");
                    update_part(&mut hasher, environment_id.as_bytes());
                    update_part(&mut hasher, cwd.inferred_native_path_string().as_bytes());
                    update_part(
                        &mut hasher,
                        source_path.inferred_native_path_string().as_bytes(),
                    );
                }
                InstructionProvenance::Internal => update_part(&mut hasher, b"internal"),
            }
            update_part(&mut hasher, entry_hash);
        }
        hasher.finalize().into()
    }

    fn render_stable_context(&self) -> RenderedStableContext {
        if self.has_multiple_project_environments() {
            self.render_environment_labeled_text()
        } else {
            self.render_legacy_text()
        }
    }

    fn render_legacy_text(&self) -> RenderedStableContext {
        let mut output = StableContextRenderer::new(self.entries.len());
        let mut has_previous = false;
        let mut previous_was_project = false;
        if let Some(instructions) = &self.user_instructions {
            output.push_user_instructions(&instructions.text);
            has_previous = true;
        }
        for entry in &self.entries {
            let source_path = match &entry.provenance {
                InstructionProvenance::Project { source_path, .. } => Some(source_path),
                InstructionProvenance::Internal => None,
            };
            let is_project = source_path.is_some();
            if has_previous {
                // The project-doc marker tells the model where workspace-scoped
                // instructions begin, so it is only needed on the transition
                // from user or internal instructions to project instructions.
                let separator = if is_project && !previous_was_project {
                    AGENTS_MD_SEPARATOR
                } else {
                    "\n\n"
                };
                output.push_str(separator);
            }
            if let Some(source_path) = source_path {
                output.push_str(&project_instruction_source_header(source_path));
            }
            output.push_entry(&entry.contents);
            has_previous = true;
            previous_was_project = is_project;
        }
        output.finish()
    }

    fn render_environment_labeled_text(&self) -> RenderedStableContext {
        let mut output = StableContextRenderer::new(self.entries.len());
        let mut has_previous = false;
        let mut previous_environment: Option<(&str, &PathUri)> = None;
        if let Some(instructions) = &self.user_instructions {
            output.push_user_instructions(&instructions.text);
            has_previous = true;
        }
        for entry in &self.entries {
            match &entry.provenance {
                InstructionProvenance::Project {
                    source_path,
                    environment_id,
                    cwd,
                } => {
                    if has_previous {
                        output.push_str("\n\n");
                    }
                    // One environment can contribute several hierarchical AGENTS.md files from
                    // its project root through its cwd. Label that environment once for the
                    // complete group rather than repeating the label before every file.
                    let environment = (environment_id.as_str(), cwd);
                    if previous_environment != Some(environment) {
                        output.push_str(&format!(
                            "for `{}` with cwd {}\n\n",
                            environment_id,
                            cwd.inferred_native_path_string()
                        ));
                    }
                    output.push_str(&project_instruction_source_header(source_path));
                    output.push_entry(&entry.contents);
                    previous_environment = Some(environment);
                }
                InstructionProvenance::Internal => {
                    if has_previous {
                        output.push_str("\n\n");
                    }
                    output.push_entry(&entry.contents);
                    previous_environment = None;
                }
            }
            has_previous = true;
        }
        output.finish()
    }

    pub(crate) fn contextual_user_fragment_with_text(
        &self,
        text: String,
    ) -> ContextUserInstructions {
        // Multiple selected environments need labels even for a sole contributor.
        let directory = if self.has_multiple_project_environments() {
            None
        } else {
            self.single_project_cwd()
                .map(PathUri::inferred_native_path_string)
        };
        ContextUserInstructions { directory, text }
    }

    fn has_multiple_project_environments(&self) -> bool {
        if self.environment_labels_required {
            return true;
        }
        let mut first_environment_id = None;
        self.entries.iter().any(|entry| {
            let InstructionProvenance::Project { environment_id, .. } = &entry.provenance else {
                return false;
            };
            match first_environment_id {
                Some(first_environment_id) => first_environment_id != environment_id,
                None => {
                    first_environment_id = Some(environment_id);
                    false
                }
            }
        })
    }

    fn single_project_cwd(&self) -> Option<&PathUri> {
        self.entries
            .iter()
            .find_map(|entry| match &entry.provenance {
                InstructionProvenance::Project { cwd, .. } => Some(cwd),
                InstructionProvenance::Internal => None,
            })
    }
}
