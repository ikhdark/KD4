//! Resolve mutation aliases and continuity identities for verification, leases and publication.
use std::collections::HashMap;
use std::collections::HashSet;

use codex_exec_server::ExecutorFileSystem;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::PathUri;

use crate::ApplyPatchError;
use crate::Hunk;
use crate::IoError;
use crate::ParseError;

/// Windows compares names by one-to-one UTF-16 upcasing, not contextual
/// Unicode lowercasing (AΣ and aσ) or multi-character expansions. Preserve
/// the ASCII spelling used by existing patch locks. Never use for continuity.
pub(crate) fn windows_name_key(name: &str) -> String {
    #[cfg(windows)]
    {
        #[link(name = "ntdll", kind = "raw-dylib")]
        unsafe extern "system" {
            fn RtlUpcaseUnicodeChar(source: u16) -> u16;
        }
        name.chars().map(|ch| {
            if ch.is_ascii() || ch.len_utf16() != 1 {
                return ch.to_ascii_lowercase();
            }
            // SAFETY: this pure NT mapping takes and returns one WCHAR by value.
            let upper = unsafe { RtlUpcaseUnicodeChar(ch as u16) };
            char::from_u32(u32::from(upper)).unwrap_or(ch).to_ascii_lowercase()
        }).collect()
    }
    #[cfg(not(windows))]
    name.to_lowercase()
}

/// Alias chains and all mutation and guard endpoints belong to the approval.
/// A later lookup may validate them, never select a different chain or target.
#[derive(Debug, PartialEq)]
pub(crate) struct MutationEndpoints {
    pub(crate) previous_updates: Vec<Option<usize>>,
    pub(crate) resolved: HashMap<PathUri, ResolvedEndpoint>,
    pub(crate) bound: HashMap<PathUri, PathUri>,
    pub(crate) objects: HashMap<PathUri, String>,
}

#[derive(Debug, PartialEq)]
pub(crate) struct ResolvedEndpoint {
    pub(crate) lease: PathUri,
    pub(crate) continuity: PathUri,
    missing_parents: usize,
    pub(crate) mutated: bool,
}

impl MutationEndpoints {

    pub(crate) async fn revalidate(
        &self,
        fs: &dyn ExecutorFileSystem,
        sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
        is_cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), ApplyPatchError> {
        // Compare each spelling, not just the set of lease keys: aliases
        // can split, coalesce or swap while all file bytes stay identical.
        for (path, approved) in &self.resolved {
            crate::check_patch_cancelled(is_cancelled)?;
            let current = resolve_endpoint_identity(fs, path, sandbox, approved.mutated).await
                .map_err(|error| lookup_error(path, self.bound.contains_key(path), error))?;
            if current.lease != approved.lease || current.continuity != approved.continuity {
                return Err(stale_endpoint(path));
            }
        }
        crate::check_patch_cancelled(is_cancelled)
    }

    pub(crate) async fn publication_endpoint(
        &self,
        fs: &dyn ExecutorFileSystem,
        path: &PathUri,
        sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
        created: &HashSet<PathUri>,
    ) -> Result<PathUri, ApplyPatchError> {
        let approved = self.resolved.get(path).ok_or_else(|| stale_endpoint(path))?;
        let (ancestor, missing) = resolve_ancestor(fs, path, sandbox).await
            .map_err(|error| lookup_error(path, self.bound.contains_key(path), error))?;
        let current = continuity_path(&ancestor, &missing)?;
        if current != approved.continuity
            && !(self.bound.is_empty() && fs.uses_host_native_paths()
                && approved.matches_created_parents(&current, created, fs, sandbox).await)
        {
            return Err(stale_endpoint(path));
        }
        Ok(current)
    }

    pub(crate) fn record_created_parents(
        &self,
        path: &PathUri,
        published: &PathUri,
        created: &mut HashSet<PathUri>,
    ) {
        created.extend(published.ancestors().skip(1).take(self.resolved[path].missing_parents));
    }
}

impl ResolvedEndpoint {
    // A previous destination may have materialized NewDir before newdir/b.
    // Accept only its stored spelling, never a different leaf, an existing
    // ancestor, an unknown case policy or a change to a bound workspace plan.
    async fn matches_created_parents(
        &self,
        current: &PathUri,
        created: &HashSet<PathUri>,
        fs: &dyn ExecutorFileSystem,
        sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
    ) -> bool {
        if created.is_empty() || current.infer_path_convention() != Some(PathConvention::Windows)
            || current.basename() != self.continuity.basename()
        {
            return false;
        }
        // Native publication still pins every component without following
        // links and compares the stored parent and leaf with this identity.
        let parents = self.continuity.ancestors().zip(current.ancestors()).skip(1);
        for (expected, actual) in parents.take(self.missing_parents) {
            let (Some(expected_name), Some(actual_name), Some(parent)) =
                (expected.basename(), actual.basename(), actual.parent())
            else {
                return false;
            };
            if expected_name != actual_name
                && (!created.contains(&actual)
                    || windows_name_key(&expected_name) != windows_name_key(&actual_name)
                    || !matches!(fs.directory_case_sensitive(&parent, sandbox).await, Ok(Some(false))))
            {
                return false;
            }
            if expected.parent().as_ref() == Some(&parent) {
                return true;
            }
        }
        false
    }
}

pub(crate) fn has_binding(guards: &[crate::FileRevisionGuard]) -> bool {
    guards.iter().any(|guard| guard.endpoint.is_some())
}

pub(crate) fn is_path_conflict(source: &std::io::Error) -> bool {
    // Win32 canonicalization can report a cycle (1921) or a reparse
    // failure before the pinned open has a chance to tag the mismatch.
    const ERROR_STOPPED_ON_SYMLINK: i32 = 681;
    const ERROR_SYMLINK_CLASS_DISABLED: i32 = 1463;
    const ERROR_SYMLINK_NOT_SUPPORTED: i32 = 1464;
    const ERROR_CANT_RESOLVE_FILENAME: i32 = 1921;
    const ERROR_INVALID_REPARSE_DATA: i32 = 4392;
    const ERROR_REPARSE_TAG_INVALID: i32 = 4393;
    const ERROR_REPARSE_TAG_MISMATCH: i32 = 4394;
    const ERROR_REPARSE_POINT_ENCOUNTERED: i32 = 4395;
    matches!(source.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory)
        || codex_exec_server::is_guarded_path_mismatch(source)
        || (cfg!(windows) && matches!(source.raw_os_error(), Some(
            ERROR_STOPPED_ON_SYMLINK | ERROR_SYMLINK_CLASS_DISABLED | ERROR_SYMLINK_NOT_SUPPORTED
            | ERROR_CANT_RESOLVE_FILENAME | ERROR_INVALID_REPARSE_DATA | ERROR_REPARSE_TAG_INVALID
            | ERROR_REPARSE_TAG_MISMATCH | ERROR_REPARSE_POINT_ENCOUNTERED
        )))
}

fn lookup_error(path: &PathUri, bound: bool, error: ApplyPatchError) -> ApplyPatchError {
    match &error {
        ApplyPatchError::IoError(io) if bound && is_path_conflict(&io.source) => stale_endpoint(path),
        _ => error,
    }
}

pub(crate) fn stale_endpoint(path: &PathUri) -> ApplyPatchError {
    ApplyPatchError::RevisionGuardMismatch(format!("Workspace endpoint changed or unavailable for {path}"))
}

/// Never read a redirected preimage, even to explain a refusal or reconcile rollback.
pub(crate) async fn bound_bytes(
    fs: &dyn ExecutorFileSystem,
    path: &PathUri,
    endpoint: &PathUri,
    sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
) -> Result<Vec<u8>, ApplyPatchError> {
    match fs.read_file_bounded_no_follow(path, codex_exec_server::MAX_READ_FILE_BYTES as usize, sandbox).await {
        Ok(Some((bytes, Some(opened))))
            if PathUri::from_host_native_path(&opened).as_ref().ok() == Some(endpoint) => Ok(bytes),
        Ok(_) => Err(stale_endpoint(path)),
        Err(source) => {
            if is_path_conflict(&source)
                || match fs.get_metadata(path, sandbox).await {
                    Ok(m) => !m.is_file || m.is_symlink,
                    Err(error) => is_path_conflict(&error),
                }
            {
                return Err(stale_endpoint(path));
            }
            Err(ApplyPatchError::IoError(IoError {
                context: format!("Failed to open guarded source {path}"), source,
            }))
        }
    }
}

pub(crate) async fn read_text(
    fs: &dyn ExecutorFileSystem,
    path: &PathUri,
    endpoint: Option<&PathUri>,
    sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
) -> Result<String, ApplyPatchError> {
    if let Some(endpoint) = endpoint {
        let bytes = bound_bytes(fs, path, endpoint, sandbox).await?;
        return String::from_utf8(bytes).map_err(|_| stale_endpoint(path));
    }
    fs.read_file_text(path, sandbox).await.map_err(|source| ApplyPatchError::IoError(IoError {
        context: format!("Failed to read patch source {path}"), source,
    }))
}

/// An ordinary preparation conflict can be amended. An endpoint-bound plan
/// cannot reuse a revision we have already observed to be stale.
pub(crate) fn verify_revision(matches: bool, bound: bool, message: impl FnOnce() -> String) -> anyhow::Result<()> {
    if matches {
        return Ok(());
    }
    if bound {
        return Err(ApplyPatchError::RevisionGuardMismatch(message()).into());
    }
    anyhow::bail!(message())
}

pub(crate) async fn checked_continuity_identity(
    fs: &dyn ExecutorFileSystem,
    path: &PathUri,
    sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
    expected: Option<&PathUri>,
) -> Result<String, ApplyPatchError> {
    let identity = mutation_continuity_identity(fs, path, sandbox).await
        .map_err(|error| lookup_error(path, expected.is_some(), error))?;
    if let Some(expected) = expected
        && (!fs.uses_host_native_paths() || identity != expected.as_str())
    {
        return Err(stale_endpoint(path));
    }
    Ok(identity)
}

pub(crate) async fn resolve_mutation_endpoints(
    hunks: &[Hunk],
    guards: &[crate::FileRevisionGuard],
    cwd: &PathUri,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<(MutationEndpoints, crate::PreflightConflicts), ApplyPatchError> {
    let mut conflicts = crate::PreflightConflicts::default();
    let mut bound = HashMap::new();
    let mut objects = HashMap::new();
    for guard in guards {
        if let Some(endpoint) = &guard.endpoint {
            let path = cwd.join(&guard.path.to_string_lossy())?;
            if let Some(object) = &guard.object
                && objects.insert(path.clone(), object.clone()).is_some()
            {
                return Err(stale_endpoint(&path));
            }
            if bound.insert(path.clone(), endpoint.clone()).is_some_and(|prior| prior != *endpoint) {
                return Err(stale_endpoint(&path));
            }
        }
    }
    let mut resolved: HashMap<PathUri, ResolvedEndpoint> = HashMap::new();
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
        let move_path = hunk.resolve_move_path(cwd)?;
        if !bound.is_empty() && (!bound.contains_key(&source_path) || move_path.is_some()) {
            return Err(ParseError::InvalidPatchError(
                "workspace inversion requires an endpoint guard for each in-place edit".into(),
            ).into());
        }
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
        for (position, path) in std::iter::once(source_path).chain(move_path).enumerate() {
            let destination = position != 0;
            crate::check_patch_cancelled(is_cancelled)?;
            let identity = match resolved.get(&path) {
                Some(endpoint) => endpoint.lease.clone(),
                None => {
                    let endpoint = resolve_endpoint_identity(fs, &path, sandbox, /*mutated*/ true).await
                        .map_err(|error| lookup_error(&path, bound.contains_key(&path), error))?;
                    if let Some(expected) = bound.get(&path)
                        && (!fs.uses_host_native_paths() || endpoint.continuity != *expected)
                    {
                        return Err(stale_endpoint(&path));
                    }
                    let identity = endpoint.lease.clone();
                    resolved.insert(path.clone(), endpoint);
                    identity
                }
            };
            if let Some((previous_path, previous_hunk, previous_in_place, previous_snapshot_guarded, previous_destination)) =
                mutation_endpoints.insert(identity, (path.clone(), hunk_index + 1, in_place, snapshot_guarded, destination))
            {
                if !bound.is_empty() && (previous_path != path || objects.contains_key(&path)) {
                    return Err(stale_endpoint(&path));
                }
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
                conflicts.push(ParseError::InvalidPatchError(format!(
                    "{same_move}path '{}' (hunk {}) is mutated more than once in the same patch; it identifies the same endpoint as '{}' (hunk {previous_hunk}). Combine edits into one Update File hunk, including edits to a move destination.",
                    path.inferred_native_path_string(),
                    hunk_index + 1,
                    previous_path.inferred_native_path_string(),
                )).into(), false);
                for (index, is_destination) in [(previous_hunk - 1, previous_destination), (hunk_index, destination)] {
                    conflicts.rejected.push(crate::PreflightEndpointFailure {
                        hunk_index: index, destination: is_destination, observed: None,
                    });
                }
                // A second mutation cannot assume either the original bytes or
                // its predecessor's output. A move destination collision alone
                // does not invalidate the independent move source.
                if !destination {
                    conflicts.blocked_sources.insert(hunk_index);
                }
            }
        }
    }

    // Visit guard-only paths last so that shared leases never downgrade
    // mutations. Even a hash-only guard must stay on its approved endpoint.
    for guard in guards {
        crate::check_patch_cancelled(is_cancelled)?;
        let path = cwd.join(&guard.path.to_string_lossy())?;
        let endpoint = match resolved.entry(path.clone()) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => entry.insert(
                resolve_endpoint_identity(fs, &path, sandbox, /*mutated*/ false).await
                    .map_err(|error| lookup_error(&path, guard.endpoint.is_some(), error))?,
            ),
        };
        if let Some(expected) = &guard.endpoint
            && (!fs.uses_host_native_paths() || endpoint.continuity != *expected)
        {
            return Err(stale_endpoint(&path));
        }
    }
    for path in objects.keys() {
        if !resolved.get(path).is_some_and(|endpoint| endpoint.mutated) {
            return Err(stale_endpoint(path));
        }
    }
    Ok((MutationEndpoints { previous_updates, resolved, bound, objects }, conflicts))
}

/// Continuity identity a committed delta records for later operations, captured
/// before mutation like the guard identity. A prospective (missing) segment keeps
/// its requested spelling instead of the guard's conservative fold: creating it
/// publishes exactly that spelling (a case variant would have resolved), which is
/// the canonical spelling later operations on the created path resolve. The
/// one-mutation-per-endpoint guard and leases keep their conservative spelling.
pub async fn mutation_continuity_identity(
    fs: &dyn ExecutorFileSystem,
    path: &PathUri,
    sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
) -> Result<String, ApplyPatchError> {
    let (ancestor, missing) = resolve_ancestor(fs, path, sandbox).await?;
    Ok(continuity_path(&ancestor, &missing)?.to_string())
}

fn continuity_path(ancestor: &PathUri, missing: &[String]) -> Result<PathUri, ApplyPatchError> {
    let mut resolved = ancestor.clone();
    for segment in missing.iter().rev() {
        resolved = resolved.join(segment)?;
    }
    Ok(resolved)
}

async fn resolve_ancestor(
    fs: &dyn ExecutorFileSystem,
    path: &PathUri,
    sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
) -> Result<(PathUri, Vec<String>), ApplyPatchError> {
    let resolution_error = |source| {
        ApplyPatchError::IoError(IoError {
            context: format!("Failed to resolve mutation endpoint {}", path.inferred_native_path_string()),
            source,
        })
    };
    let no_ancestor = || {
        resolution_error(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no existing ancestor for mutation endpoint",
        ))
    };
    let mut candidate = path.clone();
    let mut missing_segments = Vec::new();
    let resolved = loop {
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
                missing_segments.push(candidate.basename().ok_or_else(no_ancestor)?);
                candidate = candidate.parent().ok_or_else(no_ancestor)?;
            }
            Err(source) => return Err(resolution_error(source)),
        }
    };
    Ok((resolved, missing_segments))
}

async fn resolve_endpoint_identity(
    fs: &dyn ExecutorFileSystem,
    path: &PathUri,
    sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
    mutated: bool,
) -> Result<ResolvedEndpoint, ApplyPatchError> {
    // Both identities must describe one lookup, never two different
    // resolutions of a mutable symlink or junction.
    let (mut resolved, missing_segments) = resolve_ancestor(fs, path, sandbox).await?;
    let continuity = continuity_path(&resolved, &missing_segments)?;
    let windows = resolved.infer_path_convention() == Some(PathConvention::Windows);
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
            resolved = resolved.join(&windows_name_key(segment))?;
        } else {
            resolved = resolved.join(segment)?;
        }
    }

    Ok(ResolvedEndpoint {
        lease: resolved, continuity, mutated,
        missing_parents: missing_segments.len().saturating_sub(1),
    })
}
