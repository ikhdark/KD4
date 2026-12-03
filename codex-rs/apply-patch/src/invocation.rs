use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::LazyLock;

use codex_exec_server::ExecutorFileSystem;
use tree_sitter::Node;
use tree_sitter::Parser;
use tree_sitter::Query;
use tree_sitter::QueryCursor;
use tree_sitter::StreamingIterator;
use tree_sitter_bash::LANGUAGE as BASH;

use crate::ApplyPatchAction;
use crate::ApplyPatchArgs;
use crate::ApplyPatchError;
use crate::ApplyPatchFileChange;
use crate::ApplyPatchFileUpdate;
use crate::AppliedPatch;
use crate::IoError;
use crate::MaybeApplyPatchVerified;
use crate::parser::Hunk;
use crate::parser::MAX_PATCH_INPUT_BYTES;
use crate::parser::ParseError;
use crate::parser::parse_patch;
use crate::parser::parse_patch_parts;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::PathUri;
use std::str::Utf8Error;
use tree_sitter::LanguageError;

const APPLY_PATCH_COMMANDS: [&str; 2] = ["apply_patch", "applypatch"];

#[derive(Debug, PartialEq)]
enum MaybeApplyPatch {
    Body(ApplyPatchArgs),
    ShellParseError(ExtractHeredocError),
    PatchParseError(ParseError),
    NotApplyPatch,
}

#[derive(Debug, PartialEq)]
pub enum ExtractHeredocError {
    CommandDidNotStartWithApplyPatch,
    FailedToLoadBashGrammar(LanguageError),
    HeredocNotUtf8(Utf8Error),
    FailedToParsePatchIntoAst,
}

fn classify_shell_name(shell: &str, convention: PathConvention) -> Option<String> {
    let basename = convention.path_segments(shell).next_back()?;
    let stem = basename
        .rsplit_once('.')
        .and_then(|(stem, _extension)| (!stem.is_empty()).then_some(stem))
        .unwrap_or(basename);
    Some(stem.to_ascii_lowercase())
}

#[derive(Clone, Copy)]
enum PatchShell {
    Posix,
    PowerShell,
    Cmd,
}

fn parse_shell_script<'a>(argv: &'a [String], cwd: &PathUri) -> Option<(PatchShell, &'a str)> {
    let [shell, flags @ .., command_flag, script] = argv else {
        return None;
    };
    // A maximum-sized patch still needs room for the shell wrapper and cd path.
    // Oversized ordinary shell programs fall through to their normal execution
    // path without allocating a Bash tree for interception.
    const MAX_SHELL_PATCH_BYTES: usize = MAX_PATCH_INPUT_BYTES + 64 * 1024;
    if script.len() > MAX_SHELL_PATCH_BYTES {
        return None;
    }
    let convention = cwd.infer_path_convention()?;
    let shell = match classify_shell_name(shell, convention)?.as_str() {
        "bash" | "zsh" | "sh" if flags.is_empty() && matches!(command_flag.as_str(), "-lc" | "-c") => {
            PatchShell::Posix
        }
        "pwsh" | "powershell"
            if command_flag.eq_ignore_ascii_case("-command")
                && flags.iter().all(|flag| {
                    ["-NoProfile", "-NonInteractive", "-NoLogo"]
                        .iter()
                        .any(|known| flag.eq_ignore_ascii_case(known))
                }) =>
        {
            PatchShell::PowerShell
        }
        "cmd" if flags.is_empty() && command_flag.eq_ignore_ascii_case("/c") => PatchShell::Cmd,
        _ => return None,
    };
    Some((shell, script))
}

/// `cwd` supplies the path convention used to interpret the shell executable in `argv`.
fn maybe_parse_apply_patch(argv: &[String], cwd: &PathUri) -> MaybeApplyPatch {
    match argv {
        // Direct invocation: apply_patch <patch>
        [cmd, body] if APPLY_PATCH_COMMANDS.contains(&cmd.as_str()) => match parse_patch(body) {
            Ok(source) => MaybeApplyPatch::Body(source),
            Err(e) => MaybeApplyPatch::PatchParseError(e),
        },
        // Shell heredoc form: (optional `cd <path> &&`) apply_patch <<'EOF' ...
        _ => match parse_shell_script(argv, cwd) {
            Some((shell, script)) => match extract_apply_patch_from_bash(shell, script) {
                Ok((body, workdir)) => match parse_patch(body.as_ref()) {
                    Ok(mut source) => {
                        source.workdir = workdir;
                        MaybeApplyPatch::Body(source)
                    }
                    Err(e) => MaybeApplyPatch::PatchParseError(e),
                },
                Err(ExtractHeredocError::CommandDidNotStartWithApplyPatch) => {
                    MaybeApplyPatch::NotApplyPatch
                }
                Err(e) => MaybeApplyPatch::ShellParseError(e),
            },
            None => MaybeApplyPatch::NotApplyPatch,
        },
    }
}

/// Resolves a parsed patch command's working directory without reading the filesystem.
/// Callers can acquire that workspace's mutation guard before filesystem verification.
/// Non-patch commands and invalid paths return `None`; verification reports their errors.
pub fn apply_patch_command_cwd(argv: &[String], cwd: &PathUri) -> Option<PathUri> {
    apply_patch_command_scope(argv, cwd).map(|(patch_cwd, _hunks)| patch_cwd)
}

/// Like [`apply_patch_command_cwd`], and also returns the parsed hunks, whose
/// paths are relative to that directory, so callers can claim the patch's own
/// endpoints rather than the whole workspace before verification.
pub fn apply_patch_command_scope(argv: &[String], cwd: &PathUri) -> Option<(PathUri, Vec<Hunk>)> {
    match argv {
        [cmd, body] if APPLY_PATCH_COMMANDS.contains(&cmd.as_str()) => {
            let (_, (hunks, _, _)) = parse_patch_parts(body).ok()?;
            Some((cwd.clone(), hunks))
        }
        _ => {
            let (shell, script) = parse_shell_script(argv, cwd)?;
            let (body, workdir) = extract_apply_patch_from_bash(shell, script).ok()?;
            let (_, (hunks, _, _)) = parse_patch_parts(body.as_ref()).ok()?;
            let patch_cwd = match workdir {
                Some(dir) => cwd.join(&dir).ok()?,
                None => cwd.clone(),
            };
            Some((patch_cwd, hunks))
        }
    }
}

/// `cwd` must identify an absolute environment-native path so relative patch paths can be
/// resolved without projecting them onto the app-server or exec-server host.
pub async fn maybe_parse_apply_patch_verified(
    argv: &[String],
    cwd: &PathUri,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
) -> MaybeApplyPatchVerified {
    maybe_parse_apply_patch_verified_inner(argv, cwd, fs, sandbox, None).await
}

/// Parses and verifies an intercepted patch against the environment already selected by the
/// containing shell command. An explicit patch environment header may confirm that selection, but
/// it must not redirect the patch to a different environment.
pub async fn maybe_parse_apply_patch_verified_for_environment(
    argv: &[String],
    cwd: &PathUri,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
    selected_environment_id: &str,
) -> MaybeApplyPatchVerified {
    maybe_parse_apply_patch_verified_inner(argv, cwd, fs, sandbox, Some(selected_environment_id))
        .await
}

async fn maybe_parse_apply_patch_verified_inner(
    argv: &[String],
    cwd: &PathUri,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
    selected_environment_id: Option<&str>,
) -> MaybeApplyPatchVerified {
    // Detect a raw patch body passed directly as the command or as the body of a shell
    // script. In these cases, report an explicit error rather than applying the patch.
    if let [body] = argv
        && body.len() <= MAX_PATCH_INPUT_BYTES
        && body.contains(crate::parser::BEGIN_PATCH_MARKER)
        && parse_patch_parts(body).is_ok()
    {
        return MaybeApplyPatchVerified::CorrectnessError(ApplyPatchError::ImplicitInvocation);
    }
    if let Some((_, script)) = parse_shell_script(argv, cwd) {
        if script.contains(crate::parser::BEGIN_PATCH_MARKER) {
            if parse_patch_parts(script).is_ok() {
                return MaybeApplyPatchVerified::CorrectnessError(
                    ApplyPatchError::ImplicitInvocation,
                );
            }
        } else if !APPLY_PATCH_COMMANDS
            .iter()
            .any(|name| script.contains(name))
        {
            return MaybeApplyPatchVerified::NotApplyPatch;
        }
    }

    match maybe_parse_apply_patch(argv, cwd) {
        MaybeApplyPatch::Body(args) => {
            if let Some(selected_environment_id) = selected_environment_id
                && let Some(patch_environment_id) = args.environment_id.as_deref()
                && patch_environment_id != selected_environment_id
            {
                return MaybeApplyPatchVerified::CorrectnessError(
                    ApplyPatchError::EnvironmentIdMismatch {
                        patch_environment_id: patch_environment_id.to_string(),
                        selected_environment_id: selected_environment_id.to_string(),
                    },
                );
            }
            verify_apply_patch_args(args, cwd, fs, sandbox).await
        }
        MaybeApplyPatch::ShellParseError(e) => MaybeApplyPatchVerified::ShellParseError(e),
        MaybeApplyPatch::PatchParseError(e) => MaybeApplyPatchVerified::CorrectnessError(e.into()),
        MaybeApplyPatch::NotApplyPatch => MaybeApplyPatchVerified::NotApplyPatch,
    }
}

pub async fn verify_apply_patch_args(
    args: ApplyPatchArgs,
    cwd: &PathUri,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
) -> MaybeApplyPatchVerified {
    match try_verify_apply_patch_args(args, cwd, fs, sandbox).await {
        Ok(action) => MaybeApplyPatchVerified::Body(action),
        Err(err) => MaybeApplyPatchVerified::CorrectnessError(err),
    }
}

async fn try_verify_apply_patch_args(
    args: ApplyPatchArgs,
    cwd: &PathUri,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
) -> Result<ApplyPatchAction, ApplyPatchError> {
    let ApplyPatchArgs {
        patch,
        hunks,
        revision_guards,
        workdir,
        ..
    } = args;
    let effective_cwd = workdir
        .as_ref()
        .map(|dir| cwd.join(dir))
        .transpose()?
        .unwrap_or_else(|| cwd.clone());
    if workdir.is_some() && !fs.get_metadata(&effective_cwd, sandbox).await?.is_directory {
        return Err(ParseError::InvalidPatchError(format!(
            "cd target is not a directory: {}",
            effective_cwd.inferred_native_path_string()
        ))
        .into());
    }

    let previous_updates = validate_mutation_endpoints(&hunks, &effective_cwd, fs, sandbox).await?;
    crate::validate_revision_guards(&revision_guards, &effective_cwd, fs, sandbox).await?;
    // Preflight has already read every delete and update source and derived
    // each update, so the proposed changes reuse that snapshot.
    let prepared =
        crate::preflight_hunks(&hunks, &previous_updates, &effective_cwd, fs, sandbox).await?;
    let destination_preimages =
        crate::capture_destination_preimages(&hunks, &effective_cwd, fs, sandbox).await?;
    crate::validate_revision_guards(&revision_guards, &effective_cwd, fs, sandbox).await?;

    let mut changes = HashMap::new();
    let mut updates = HashMap::new();
    // Repeated updates of one file propose one change under the first hunk's
    // path, from the source it read to the last hunk's result.
    let roots = crate::update_roots(&previous_updates);
    let mut has_successor = vec![false; previous_updates.len()];
    for previous in previous_updates.into_iter().flatten() {
        has_successor[previous] = true;
    }
    for (index, (hunk, candidate)) in hunks.iter().zip(&prepared).enumerate() {
        let mut path = hunk.resolve_path(&effective_cwd)?;
        let change = match (hunk, candidate) {
            (Hunk::AddFile { contents, .. }, _) => ApplyPatchFileChange::Add { content: contents.clone() },
            (Hunk::DeleteFile { .. }, Some(prepared)) => ApplyPatchFileChange::Delete {
                content: prepared.original_contents.to_string(),
            },
            (Hunk::UpdateFile { move_path, .. }, Some(candidate)) => {
                if has_successor[index] {
                    continue;
                }
                let first = roots[index];
                let source = if first == index {
                    candidate
                } else {
                    path = hunks[first].resolve_path(&effective_cwd)?;
                    prepared[first].as_ref().ok_or_else(|| {
                        ApplyPatchError::ComputeReplacements(format!(
                            "patch preflight did not prepare {}",
                            path.inferred_native_path_string()
                        ))
                    })?
                };
                // Select the initial and final snapshots directly: the last
                // hunk's intermediate preimage is not part of the preview.
                let preview = AppliedPatch {
                    original_contents: source.original_contents.clone(),
                    new_contents: candidate.new_contents.clone(),
                };
                updates.insert(
                    path,
                    (
                        preview,
                        move_path
                            .as_ref()
                            .map(|path| effective_cwd.join(&path.to_string_lossy()))
                            .transpose()?,
                    ),
                );
                continue;
            }
            (Hunk::DeleteFile { .. } | Hunk::UpdateFile { .. }, None) => {
                return Err(ApplyPatchError::ComputeReplacements(format!(
                    "patch preflight did not prepare {}",
                    path.inferred_native_path_string()
                )));
            }
        };
        changes.insert(path, change);
    }
    for (path, (prepared, move_path)) in updates {
        let ApplyPatchFileUpdate {
            unified_diff,
            content: new_content,
            ..
        } = prepared.into_file_update(/*context*/ 1).await?;
        changes.insert(
            path,
            ApplyPatchFileChange::Update {
                unified_diff,
                move_path,
                new_content,
            },
        );
    }
    Ok(ApplyPatchAction {
        changes,
        destination_preimages,
        prepared,
        prepared_hunks: hunks,
        prepared_guards: revision_guards,
        prepared_request_sha256: crate::prepared_request_sha256(&patch, &effective_cwd),
        patch,
        cwd: effective_cwd,
    })
}

/// Check the complete endpoint set before either verified or standalone writes.
/// Repeated `Update File` hunks without a move edit one file in sequence: for
/// each hunk, the result names the earlier hunk whose result it edits.
pub(crate) async fn validate_mutation_endpoints(
    hunks: &[Hunk],
    cwd: &PathUri,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
) -> Result<Vec<Option<usize>>, ApplyPatchError> {
    resolve_mutation_endpoints(hunks, cwd, fs, sandbox, &|| false).await
        .map(|(previous_updates, _)| previous_updates)
}

pub(crate) async fn resolve_mutation_endpoints(
    hunks: &[Hunk],
    cwd: &PathUri,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<(Vec<Option<usize>>, HashMap<PathUri, String>), ApplyPatchError> {
    let mut resolved: HashMap<PathUri, String> = HashMap::new();
    let mut mutation_endpoints = HashMap::new();
    let mut previous_updates = vec![None; hunks.len()];
    for (hunk_index, hunk) in hunks.iter().enumerate() {
        crate::check_patch_cancelled(is_cancelled)?;
        if hunk.has_exact_anchor()
            && (!fs.uses_host_native_paths()
                || matches!(hunk, Hunk::UpdateFile { move_path: Some(_), .. }))
        {
            return Err(ParseError::InvalidPatchError(
                "codex-anchor-exact requires an in-place update on a local filesystem with patch endpoint leases".into(),
            ).into());
        }
        let source_path = hunk.resolve_path(cwd)?;
        let move_path = match hunk {
            Hunk::UpdateFile {
                move_path: Some(move_path),
                ..
            } => Some(cwd.join(&move_path.to_string_lossy())?),
            _ => None,
        };
        let in_place = matches!(
            hunk,
            Hunk::UpdateFile {
                move_path: None,
                ..
            }
        );

        let snapshot_guarded = matches!(hunk, Hunk::UpdateFile { chunks, .. }
            if chunks.iter().any(|chunk| crate::unique_anchor::is_anchor_chunk(chunk)
                || chunk.change_context.as_deref()
                .is_some_and(|context| context.starts_with(crate::counted_replace::PREFIX))));
        for path in std::iter::once(source_path).chain(move_path) {
            crate::check_patch_cancelled(is_cancelled)?;
            let identity = match resolved.get(&path) {
                Some(identity) => identity.clone(),
                None => {
                    let identity = mutation_endpoint_identity(fs, &path, sandbox).await?;
                    resolved.insert(path.clone(), identity.clone());
                    identity
                }
            };
            if let Some((previous_path, previous_hunk, previous_in_place, previous_snapshot_guarded)) =
                mutation_endpoints.insert(identity, (path.clone(), hunk_index + 1, in_place, snapshot_guarded))
            {
                // Literal and anchor edits bind to the starting file, not an
                // earlier hunk's result, including aliased endpoint spellings.
                if in_place && previous_in_place && !snapshot_guarded && !previous_snapshot_guarded {
                    previous_updates[hunk_index] = Some(previous_hunk - 1);
                    continue;
                }
                let same_move = if previous_hunk == hunk_index + 1 {
                    "move source and destination identify the same path; "
                } else {
                    ""
                };
                return Err(ParseError::InvalidPatchError(format!(
                    "{same_move}path '{}' (hunk {}) is mutated more than once in the same patch; it identifies the same endpoint as '{}' (hunk {previous_hunk}). Combine edits into one Update File hunk, including edits to a move destination.",
                    path.inferred_native_path_string(),
                    hunk_index + 1,
                    previous_path.inferred_native_path_string(),
                ))
                .into());
            }
        }
    }

    Ok((previous_updates, resolved))
}

/// Resolve existing endpoints through links and resolve the closest existing
/// ancestor of prospective endpoints. This prevents differently-spelled paths
/// from bypassing the one-mutation-per-endpoint invariant.
pub(crate) async fn mutation_endpoint_identity(
    fs: &dyn ExecutorFileSystem,
    path: &PathUri,
    sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
) -> Result<String, ApplyPatchError> {
    resolve_endpoint_identity(fs, path, sandbox, /*fold_prospective*/ true).await
}

/// Continuity identity a committed delta records for later operations, captured
/// before mutation like the guard identity. A prospective (missing) segment keeps
/// its requested spelling instead of the guard's conservative fold: creating it
/// publishes exactly that spelling (a case variant would have resolved), which is
/// the canonical spelling later operations on the created path resolve. The
/// one-mutation-per-endpoint guard and leases keep `mutation_endpoint_identity`.
pub(crate) async fn mutation_continuity_identity(
    fs: &dyn ExecutorFileSystem,
    path: &PathUri,
    sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
) -> Result<String, ApplyPatchError> {
    resolve_endpoint_identity(fs, path, sandbox, /*fold_prospective*/ false).await
}

async fn resolve_endpoint_identity(
    fs: &dyn ExecutorFileSystem,
    path: &PathUri,
    sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
    fold_prospective: bool,
) -> Result<String, ApplyPatchError> {
    let mut candidate = path.clone();
    let mut missing_segments = Vec::new();
    let mut resolved = loop {
        match fs.canonicalize(&candidate, sandbox).await {
            Ok(resolved) => break resolved,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                // Canonicalization follows links. A present unresolved link is
                // not a prospective lexical endpoint: publication follows it.
                match fs.get_metadata(&candidate, sandbox).await {
                    Ok(metadata) if metadata.is_symlink => {
                        return Err(ApplyPatchError::IoError(IoError {
                            context: format!(
                                "Refusing unresolved symlink mutation endpoint {}",
                                path.inferred_native_path_string()
                            ),
                            source,
                        }));
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(source) => {
                        return Err(ApplyPatchError::IoError(IoError {
                            context: format!(
                                "Failed to inspect mutation endpoint {}",
                                path.inferred_native_path_string()
                            ),
                            source,
                        }));
                    }
                }
                let segment = candidate.basename().ok_or_else(|| {
                    ApplyPatchError::IoError(IoError {
                        context: format!(
                            "Failed to resolve mutation endpoint {}",
                            path.inferred_native_path_string()
                        ),
                        source: std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            "no existing ancestor for mutation endpoint",
                        ),
                    })
                })?;
                missing_segments.push(segment);
                candidate = candidate.parent().ok_or_else(|| {
                    ApplyPatchError::IoError(IoError {
                        context: format!(
                            "Failed to resolve mutation endpoint {}",
                            path.inferred_native_path_string()
                        ),
                        source: std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            "no existing ancestor for mutation endpoint",
                        ),
                    })
                })?;
            }
            Err(source) => {
                return Err(ApplyPatchError::IoError(IoError {
                    context: format!(
                        "Failed to resolve mutation endpoint {}",
                        path.inferred_native_path_string()
                    ),
                    source,
                }));
            }
        }
    };

    let windows = fold_prospective
        && resolved.infer_path_convention() == Some(PathConvention::Windows);
    let sensitive = if windows && !missing_segments.is_empty() {
        fs.directory_case_sensitive(&resolved, sandbox)
            .await
            .ok()
            .flatten()
            == Some(true)
    } else {
        !windows
    };
    for (index, segment) in missing_segments.iter().rev().enumerate() {
        // Only the existing directory can prove its child-name policy. A
        // further missing directory has no observed policy yet; keep the
        // conservative duplicate-write guard there and for legacy providers.
        if windows && !(index == 0 && sensitive) {
            resolved = resolved.join(&segment.to_lowercase())?;
        } else {
            resolved = resolved.join(segment)?;
        }
    }

    // The selected provider supplied canonical spelling. Do not fold native
    // names or render opaque paths lossily to establish endpoint identity.
    Ok(resolved.to_string())
}

#[derive(Clone, Copy)]
enum CdQuote {
    Unquoted,
    Single,
    Double,
}

fn decode_cd_path(shell: PatchShell, quote: CdQuote, path: &str) -> Option<String> {
    let result = if matches!(quote, CdQuote::Single) {
        path.to_owned()
    } else if !matches!(shell, PatchShell::Posix) {
        // The non-POSIX compatibility wrappers use native paths: a Windows
        // backslash is not a POSIX escape. Decline expressions instead.
        let is_expression = match shell {
            PatchShell::PowerShell => path.contains(['$', '`']),
            PatchShell::Cmd => path.contains(['%', '^', '!']),
            PatchShell::Posix => false,
        };
        if is_expression
            || (matches!(quote, CdQuote::Unquoted) && path.contains([' ', '\t', '\r', '\n']))
        {
            return None;
        }
        path.to_owned()
    } else {
        let mut decoded = String::with_capacity(path.len());
        let mut chars = path.chars();
        let unquoted = matches!(quote, CdQuote::Unquoted);
        while let Some(ch) = chars.next() {
            match ch {
                '\\' => {
                    let next = chars.next()?;
                    if next == '\n' {
                        continue;
                    }
                    if !unquoted && !matches!(next, '\\' | '"' | '$' | '`') {
                        decoded.push('\\');
                    }
                    decoded.push(next);
                }
                '$' | '`' => return None,
                '~' if unquoted && decoded.is_empty() => return None,
                '*' | '?' | '[' | '{' | ' ' | '\t' | '\r' | '\n' | '\'' | '"' if unquoted => {
                    return None;
                }
                _ => decoded.push(ch),
            }
        }
        decoded
    };
    // Neither a home-directory request nor a directory-stack/option argument
    // is a literal path that can safely be resolved without running the shell.
    if result.is_empty() || result.starts_with('-') || result.contains('\0') {
        return None;
    }
    // Scope discovery and verification do not know the shell's effective
    // CDPATH. Only intercept POSIX cd operands whose first component disables
    // that search (or whose leading slash makes the path absolute).
    if matches!(shell, PatchShell::Posix)
        && !matches!(result.split('/').next(), Some("" | "." | ".."))
    {
        return None;
    }
    Some(result)
}

fn heredoc_delimiter(delimiter: &str) -> Option<(&str, bool)> {
    // Restrict forms to complete, simple tokens whose quote removal agrees
    // with Tree-sitter's approximate Bash heredoc delimiter scanner.
    for quote in ['\'', '"'] {
        if let Some(inner) = delimiter
            .strip_prefix(quote)
            .and_then(|inner| inner.strip_suffix(quote))
        {
            return (!inner.is_empty() && !inner.contains([quote, '\\', '\r', '\n', '\0']))
                .then_some((inner, true));
        }
    }
    let (word, escaped) = delimiter
        .strip_prefix('\\')
        .map_or((delimiter, false), |word| (word, true));
    if word.is_empty()
        || !word
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.'))
    {
        return None;
    }
    Some((word, escaped))
}

fn heredoc_body_is_literal(body: &str) -> bool {
    // Unquoted Bash heredocs perform parameter/command/arithmetic expansion
    // and remove certain backslashes, including line continuations.
    !body.contains(['$', '`'])
        && !body
            .as_bytes()
            .windows(2)
            .any(|pair| pair[0] == b'\\' && matches!(pair[1], b'\\' | b'\n'))
        && !body.ends_with('\\')
}

fn shell_child_count(node: Node<'_>) -> usize {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .filter(|child| !child.is_extra())
        .count()
}

/// Models sometimes emit a POSIX heredoc for PowerShell or cmd.exe too. The
/// strict whole-script Bash forms below are accepted for each supported wrapper.
///
/// Extract the heredoc body (and optional `cd` workdir) from a `bash -lc` script
/// that invokes the apply_patch tool using a heredoc.
///
/// Supported top‑level forms (must be the only top‑level statement):
/// - `apply_patch <<'EOF'\n...\nEOF`
/// - `cd <path> && apply_patch <<'EOF'\n...\nEOF`
///
/// Notes about matching:
/// - Parsed with Tree‑sitter Bash and a strict query that uses anchors so the
///   heredoc‑redirected statement is the only top‑level statement.
/// - The connector between `cd` and `apply_patch` must be `&&` (not `|` or `||`).
/// - Exactly one literal path argument is allowed for `cd`, optionally quoted.
///   In a POSIX shell it must not depend on CDPATH.
/// - The only redirection is a heredoc to stdin (implicit or explicit fd 0).
/// - Unquoted heredocs are accepted only when their body needs no expansion.
/// - The apply command is validated in‑query via `#any-of?` to allow `apply_patch`
///   or `applypatch`.
/// - Preceding or trailing commands (e.g., `echo ...;` or `... && echo done`) do not match.
///
/// Returns `(heredoc_body, Some(path))` when the `cd` variant matches, or
/// `(heredoc_body, None)` for the direct form. Errors are returned if the script
/// cannot be parsed or does not match the allowed patterns.
fn extract_apply_patch_from_bash(
    shell: PatchShell,
    src: &str,
) -> std::result::Result<(Cow<'_, str>, Option<String>), ExtractHeredocError> {
    // Both accepted AST forms contain a literal command name. Reject ordinary
    // shell scripts before allocating a parser, including patch-scope probes.
    if !src.contains("<<") || !APPLY_PATCH_COMMANDS.iter().any(|name| src.contains(name)) {
        return Err(ExtractHeredocError::CommandDidNotStartWithApplyPatch);
    }
    // This function uses a Tree-sitter query to recognize one of two
    // whole-script forms, each expressed as a single top-level statement:
    //
    // 1. apply_patch <<'EOF'\n...\nEOF
    // 2. cd <path> && apply_patch <<'EOF'\n...\nEOF
    //
    // Key ideas when reading the query:
    // - dots (`.`) between named nodes enforces adjacency among named children and
    //   anchor to the start/end of the expression.
    // - we match a single redirected_statement directly under program with leading
    //   and trailing anchors (`.`). This ensures it is the only top-level statement
    //   (so prefixes like `echo ...;` or suffixes like `... && echo done` do not match).
    //
    // Overall, we want to be conservative and only match the intended forms, as other
    // forms are likely to be model errors, or incorrectly interpreted by later code.
    //
    // Named-child anchors select the expected nodes; check the full child
    // shapes of the commands and redirections before using any captured text.
    static APPLY_PATCH_QUERY: LazyLock<Query> = LazyLock::new(|| {
        let language = BASH.into();
        #[expect(clippy::expect_used)]
        Query::new(
            &language,
            r#"
            (
              program
                . (redirected_statement
                    body: (command
                            name: (command_name (word) @apply_name) .) @apply_command
                    (#any-of? @apply_name "apply_patch" "applypatch")
                    redirect: (heredoc_redirect
                                ["<<" "<<-"] @heredoc_operator
                                . (heredoc_start) @heredoc_start
                                . (heredoc_body) @heredoc
                                . (heredoc_end) @heredoc_end
                                .) @heredoc_redirect) @patch_statement
                .)

            (
              program
                . (redirected_statement
                    body: (list
                            . (command
                                name: (command_name (word) @cd_name) .
                                argument: [
                                  (word) @cd_word
                                  (string . (string_content) .) @cd_double_string
                                  (raw_string) @cd_raw_string
                                ] .) @cd_command
                            "&&"
                            . (command
                                name: (command_name (word) @apply_name) .) @apply_command
                            .)
                    (#eq? @cd_name "cd")
                    (#any-of? @apply_name "apply_patch" "applypatch")
                    redirect: (heredoc_redirect
                                ["<<" "<<-"] @heredoc_operator
                                . (heredoc_start) @heredoc_start
                                . (heredoc_body) @heredoc
                                . (heredoc_end) @heredoc_end
                                .) @heredoc_redirect) @patch_statement
                .)
            "#,
        )
        .expect("valid bash query")
    });

    let lang = BASH.into();
    let mut parser = Parser::new();
    parser
        .set_language(&lang)
        .map_err(ExtractHeredocError::FailedToLoadBashGrammar)?;
    let tree = parser
        .parse(src, None)
        .ok_or(ExtractHeredocError::FailedToParsePatchIntoAst)?;

    let bytes = src.as_bytes();
    let root = tree.root_node();
    if root.has_error() {
        return Err(ExtractHeredocError::FailedToParsePatchIntoAst);
    }
    // Query anchors ignore anonymous nodes, including an asynchronous list
    // terminator. An intercepted patch must run in the foreground.
    if root.children(&mut root.walk()).any(|child| child.kind() == "&") {
        return Err(ExtractHeredocError::CommandDidNotStartWithApplyPatch);
    }

    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(&APPLY_PATCH_QUERY, root, bytes);
    'matches: while let Some(m) = matches.next() {
        let mut heredoc = None;
        let mut delimiter = None;
        let mut end_byte = None;
        let mut strip_tabs = false;
        let mut cd_path = None;

        for capture in m.captures() {
            let name = APPLY_PATCH_QUERY.capture_names()[capture.index as usize];
            let captured = || {
                capture
                    .node
                    .utf8_text(bytes)
                    .map_err(ExtractHeredocError::HeredocNotUtf8)
            };
            match name {
                "patch_statement" | "cd_command" if shell_child_count(capture.node) != 2 => {
                    continue 'matches;
                }
                "apply_command" if shell_child_count(capture.node) != 1 => continue 'matches,
                "heredoc_redirect" => {
                    let redirect = capture.node;
                    if redirect.child_by_field_name("redirect").is_some()
                        || redirect.child_by_field_name("argument").is_some()
                        || redirect.child_by_field_name("operator").is_some()
                    {
                        continue 'matches;
                    }
                    if let Some(descriptor) = redirect.child_by_field_name("descriptor")
                        && descriptor.utf8_text(bytes) != Ok("0")
                    {
                        continue 'matches;
                    }
                }
                "heredoc" => heredoc = Some(captured()?),
                "heredoc_start" => delimiter = Some(captured()?),
                "heredoc_end" => end_byte = Some(capture.node.start_byte()),
                "heredoc_operator" => strip_tabs = captured()? == "<<-",
                "cd_word" | "cd_double_string" | "cd_raw_string" => {
                    let text = captured()?;
                    let (quote, path) = match name {
                        "cd_word" => (CdQuote::Unquoted, Some(text)),
                        "cd_double_string" => (
                            CdQuote::Double,
                            text.strip_prefix('"').and_then(|s| s.strip_suffix('"')),
                        ),
                        _ => (
                            CdQuote::Single,
                            text.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')),
                        ),
                    };
                    let Some(path) = path.and_then(|path| decode_cd_path(shell, quote, path)) else {
                        return Err(ExtractHeredocError::CommandDidNotStartWithApplyPatch);
                    };
                    cd_path = Some(path);
                }
                _ => {}
            }
        }

        if let (Some(heredoc), Some(end_byte)) = (heredoc, end_byte) {
            let Some((delimiter, quoted)) = delimiter.and_then(heredoc_delimiter) else {
                continue;
            };
            // The Bash scanner can report a delimiter prefix or consume
            // indentation beyond tabs. Require an exact shell delimiter line.
            let line_start = src[..end_byte].rfind('\n').map_or(0, |index| index + 1);
            let mut closing = src[line_start..].split('\n').next().unwrap_or_default();
            if !matches!(shell, PatchShell::Posix) {
                closing = closing.strip_suffix('\r').unwrap_or(closing);
            }
            if strip_tabs {
                closing = closing.trim_start_matches('\t');
            }
            if closing != delimiter || (!quoted && !heredoc_body_is_literal(heredoc)) {
                continue;
            }
            let heredoc = heredoc.trim_end_matches('\n');
            let heredoc = if strip_tabs
                && heredoc.len() <= MAX_PATCH_INPUT_BYTES
                && heredoc.split('\n').any(|line| line.starts_with('\t'))
            {
                let mut normalized = String::with_capacity(heredoc.len());
                for line in heredoc.split_inclusive('\n') {
                    normalized.push_str(line.trim_start_matches('\t'));
                }
                Cow::Owned(normalized)
            } else {
                Cow::Borrowed(heredoc)
            };
            return Ok((heredoc, cd_path));
        }
    }

    Err(ExtractHeredocError::CommandDidNotStartWithApplyPatch)
}
