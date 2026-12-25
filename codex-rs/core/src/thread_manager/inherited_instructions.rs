//! Owns the user instructions a child thread inherits.

use codex_extension_api::LoadedUserInstructions;
use codex_utils_absolute_path::AbsolutePathBuf;

use crate::thread_manager::*;

#[derive(serde::Serialize, serde::Deserialize)]
struct InheritedInstructionSnapshot {
    version: u8,
    source_parent_thread_id: ThreadId,
    instructions: Option<InheritedInstructionBody>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct InheritedInstructionBody {
    source: AbsolutePathBuf,
    text: String,
    sha256: String,
}

pub(crate) fn capture_inherited_user_instructions(
    parent: ThreadId,
    instructions: Option<codex_extension_api::UserInstructions>,
) -> CodexResult<String> {
    let snapshot = InheritedInstructionSnapshot {
        version: 1,
        source_parent_thread_id: parent,
        instructions: instructions.map(|instructions| {
            let digest = <sha2::Sha256 as sha2::Digest>::digest(instructions.text.as_bytes());
            InheritedInstructionBody {
                source: instructions.source,
                text: instructions.text,
                sha256: hex::encode(digest),
            }
        }),
    };
    serde_json::to_string(&snapshot).map_err(|error| CodexErr::Fatal(format!(
        "failed to retain inherited instruction snapshot: {error}"
    )))
}

fn restore_inherited_user_instructions(
    snapshot: &str,
) -> CodexResult<Option<codex_extension_api::UserInstructions>> {
    let snapshot: InheritedInstructionSnapshot = serde_json::from_str(snapshot)
        .map_err(|error| CodexErr::InvalidRequest(format!(
            "child instruction recovery is blocked: invalid inherited snapshot ({error})"
        )))?;
    if snapshot.version != 1 {
        return Err(CodexErr::InvalidRequest(
            "child instruction recovery is blocked: unsupported inherited snapshot version".to_string(),
        ));
    }
    snapshot.instructions.map(|body| {
        let digest = <sha2::Sha256 as sha2::Digest>::digest(body.text.as_bytes());
        if body.sha256 != hex::encode(digest) {
            return Err(CodexErr::InvalidRequest(
                "child instruction recovery is blocked: inherited snapshot digest mismatch".to_string(),
            ));
        }
        Ok(codex_extension_api::UserInstructions { text: body.text, source: body.source })
    }).transpose()
}

impl ThreadManagerState {
    /// Resolves the provider snapshot for a newly spawned runtime.
    ///
    /// Loads a fresh provider snapshot for:
    /// - fresh root threads;
    /// - cold resumes;
    /// - root forks.
    ///
    /// Uses an existing snapshot for:
    /// - subagents, which inherit from their parent without invoking the
    ///   provider;
    /// - running resumes and compaction paths, which retain the live session.
    ///
    /// Provider warnings only apply to fresh loads. A child cannot silently
    /// replace an unavailable inherited snapshot with an empty instruction set.
    pub(in crate::thread_manager) async fn user_instructions_for_spawn(
        &self,
        initial_history: &InitialHistory,
        session_source: &SessionSource,
        parent_thread_id: Option<ThreadId>,
        forked_from_thread_id: Option<ThreadId>,
    ) -> CodexResult<LoadedUserInstructions> {
        let is_root_agent = !session_source.is_non_root_agent();
        if is_root_agent {
            return Ok(self
                .user_instructions_provider
                .load_user_instructions()
                .await);
        }

        if let InitialHistory::Resumed(resumed) = initial_history
            && let Some(graph) = self.agent_graph_store()
            && let Some(snapshot) = graph.thread_spawn_instruction_snapshot(resumed.conversation_id)
                .await.map_err(|error| CodexErr::InvalidRequest(format!(
                    "child instruction recovery is blocked: failed to read inherited snapshot ({error})"
                )))?
        {
            return Ok(LoadedUserInstructions {
                instructions: restore_inherited_user_instructions(&snapshot)?,
                warnings: Vec::new(),
            });
        }

        // On legacy resumes without a durable snapshot, prefer the creation
        // owner from rollout history. The current routing parent may have
        // changed since the child first inherited its instructions.
        let inherited_thread_id = initial_history
            .get_resumed_session_sources()
            .and_then(|(source, _)| source.parent_thread_id())
            .or_else(|| initial_history.get_resumed_parent_thread_id())
            .or_else(|| {
                session_source
                    .parent_thread_id()
                    .or(parent_thread_id)
                    .or(forked_from_thread_id)
            });
        let instructions = match inherited_thread_id {
            // The spawn path retains only thread IDs, so look up the live
            // runtime again here to inherit its user instructions.
            Some(thread_id) => self.get_thread(thread_id).await.map_err(|error| {
                if matches!(initial_history, InitialHistory::Resumed(_))
                    && matches!(error, CodexErr::ThreadNotFound(_))
                {
                    return CodexErr::ResumeParentNotLoaded(thread_id);
                }
                CodexErr::InvalidRequest(format!(
                    "child instruction recovery is blocked: parent {thread_id} must be loaded before resuming its child ({error})"
                ))
            })?.codex.session.user_instructions().await,
            None => return Err(CodexErr::InvalidRequest(
                "child instruction recovery is blocked: inherited instruction owner is unknown".to_string(),
            )),
        };
        Ok(LoadedUserInstructions {
            instructions,
            warnings: Vec::new(),
        })
    }
}
