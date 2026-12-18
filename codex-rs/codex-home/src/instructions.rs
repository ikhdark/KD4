use std::collections::HashSet;
use std::io;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;

use codex_extension_api::LoadUserInstructionsFuture as LoadInstructionsFuture;
use codex_extension_api::LoadedUserInstructions;
use codex_extension_api::UserInstructions as Instructions;
use codex_extension_api::UserInstructionsProvider;
use codex_utils_absolute_path::AbsolutePathBuf;
use tokio::io::AsyncReadExt;
use tokio::sync::OnceCell;

const DEFAULT_AGENTS_MD_FILENAME: &str = "AGENTS.md";
const LOCAL_AGENTS_MD_FILENAME: &str = "AGENTS.override.md";
// Bound each read even if the file grows after the metadata check.
const MAX_GLOBAL_INSTRUCTIONS_BYTES: u64 = 1024 * 1024;

/// Loads user instructions from a Codex home directory.
#[derive(Clone, Debug)]
pub struct CodexHomeUserInstructionsProvider {
    codex_home: AbsolutePathBuf,
    // Cached instructions and warning history are shared across provider clones.
    state: Arc<Mutex<InstructionsState>>,
}

type RefreshFlight = OnceCell<Option<Arc<Instructions>>>;

#[derive(Debug, Default)]
struct InstructionsState {
    // Only callers that overlap this refresh share its snapshot.
    active_refresh: Weak<RefreshFlight>,
    // Failed refreshes retain the last good value; confirmed absence still clears it.
    last_successful_instructions: Option<Arc<Instructions>>,
    // Report ongoing failures once, then again if they return after recovery.
    active_warnings: HashSet<String>,
}

impl CodexHomeUserInstructionsProvider {
    /// Creates a provider rooted at the supplied absolute Codex home directory.
    pub fn new(codex_home: AbsolutePathBuf) -> Self {
        Self {
            codex_home,
            state: Arc::new(Mutex::new(InstructionsState::default())),
        }
    }

    fn join_refresh(&self) -> Arc<RefreshFlight> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(refresh) = state.active_refresh.upgrade() {
            return refresh;
        }
        let refresh = Arc::new(RefreshFlight::new());
        state.active_refresh = Arc::downgrade(&refresh);
        refresh
    }

    async fn refresh(&self) -> (Option<Arc<Instructions>>, Vec<String>) {
        let cached_source = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_successful_instructions
            .as_ref()
            .map(|instructions| instructions.source.clone());
        let (mut instructions, mut warnings, cached_source_failed) =
            self.load_from_codex_home(cached_source.as_ref()).await;

        // Only the flight initializer can commit. Retire the flight with the
        // commit, so a later caller cannot reuse this snapshot, even if older
        // callers still hold a handle to it.
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !cached_source_failed {
            state
                .last_successful_instructions
                .clone_from(&instructions);
        } else {
            instructions = state.last_successful_instructions.clone();
        }
        let previous_warnings = std::mem::take(&mut state.active_warnings);
        warnings.retain(|warning| {
            state.active_warnings.insert(warning.clone()) && !previous_warnings.contains(warning)
        });
        state.active_refresh = Weak::new();
        (instructions, warnings)
    }

    #[tracing::instrument(name = "instructions.load", skip_all, fields(provider = "global"))]
    async fn load_from_codex_home(
        &self,
        cached_source: Option<&AbsolutePathBuf>,
    ) -> (Option<Arc<Instructions>>, Vec<String>, bool) {
        let mut warnings = Vec::new();
        // Once the cached source fails, the caller retains it instead of falling back.
        let mut cached_source_failed = false;
        for candidate in [LOCAL_AGENTS_MD_FILENAME, DEFAULT_AGENTS_MD_FILENAME] {
            let path = self.codex_home.join(candidate);
            let metadata = match tokio::fs::metadata(path.as_path()).await {
                Ok(metadata) if !metadata.is_file() => continue,
                Ok(metadata) => metadata,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => {
                    warnings.push(format!(
                        "Failed to read global AGENTS.md instructions from `{}`: {err}",
                        path.display()
                    ));
                    if cached_source == Some(&path) {
                        cached_source_failed = true;
                        break;
                    }
                    continue;
                }
            };
            let data = match read_bounded_instructions(&path, metadata.len()).await {
                Ok(data) => data,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => {
                    warnings.push(format!(
                        "Failed to read global AGENTS.md instructions from `{}`: {err}",
                        path.display()
                    ));
                    if cached_source == Some(&path) {
                        cached_source_failed = true;
                        break;
                    }
                    continue;
                }
            };
            let contents = String::from_utf8_lossy(&data);
            let trimmed = contents.trim();
            if !trimmed.is_empty() {
                return (
                    Some(Arc::new(Instructions {
                        text: trimmed.to_owned(),
                        source: path,
                    })),
                    warnings,
                    false,
                );
            }
        }
        (None, warnings, cached_source_failed)
    }
}

async fn read_bounded_instructions(path: &AbsolutePathBuf, size: u64) -> io::Result<Vec<u8>> {
    let too_large = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds the {MAX_GLOBAL_INSTRUCTIONS_BYTES}-byte instruction limit"),
        )
    };
    if size > MAX_GLOBAL_INSTRUCTIONS_BYTES {
        return Err(too_large());
    }
    let file = tokio::fs::File::open(path.as_path()).await?;
    let mut data = Vec::new();
    file.take(MAX_GLOBAL_INSTRUCTIONS_BYTES + 1)
        .read_to_end(&mut data)
        .await?;
    if data.len() as u64 > MAX_GLOBAL_INSTRUCTIONS_BYTES {
        return Err(too_large());
    }
    Ok(data)
}

impl UserInstructionsProvider for CodexHomeUserInstructionsProvider {
    fn load_user_instructions(&self) -> LoadInstructionsFuture<'_> {
        Box::pin(async move {
            let refresh = self.join_refresh();
            // If the initializer is canceled, one of its waiting callers can
            // start the refresh again. It cannot commit a partial observation.
            let mut warnings = Vec::new();
            let instructions = refresh
                .get_or_init({
                    let warnings = &mut warnings;
                    move || async move {
                        let (instructions, new_warnings) = self.refresh().await;
                        *warnings = new_warnings;
                        instructions
                    }
                })
                .await
                .as_deref()
                .cloned();
            // Only the initializer delivers newly observed warnings.
            LoadedUserInstructions {
                instructions,
                warnings,
            }
        })
    }
}

