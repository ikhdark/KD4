//! Admission for native operations with enforced filesystem footprints.
//! Opaque writers exclude everything; readers commute; native mutations commute
//! only with disjoint endpoint/parent claims. Cancelled waiters remove their claims.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use tokio::sync::Notify;

// Scoped only around dispatch admission, including native-addition revalidation.
tokio::task_local! {
    pub(crate) static WORKSPACE_GATE_CALL: WorkspaceGateCall;
}

#[derive(Clone, Debug)]
pub(crate) struct WorkspaceGateCall {
    pub(crate) tool_name: String,
    pub(crate) call_id: String,
}

#[derive(Clone, Debug)]
pub(crate) struct WorkspaceGateHolder {
    pub(crate) call: WorkspaceGateCall,
    pub(crate) admitted_at: tokio::time::Instant,
    pub(crate) shared: bool,
}

impl WorkspaceGateCall {
    pub(crate) fn admitted(&self, shared: bool) -> WorkspaceGateHolder {
        WorkspaceGateHolder {
            call: self.clone(),
            admitted_at: tokio::time::Instant::now(),
            shared,
        }
    }
}

#[derive(Clone, Debug)]
enum Access {
    Read,
    Write,
    Additions(BTreeSet<PathBuf>),
}

impl Access {
    fn conflicts(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Read, Self::Read) => false,
            (Self::Additions(left), Self::Additions(right)) => left.iter().any(|left| {
                right
                    .iter()
                    .any(|right| left.starts_with(right) || right.starts_with(left))
            }),
            _ => true,
        }
    }
}

#[derive(Debug)]
struct Claim {
    identity: Arc<()>,
    access: Access,
    admitted: bool,
    holder: Option<WorkspaceGateHolder>,
}

#[derive(Debug, Default)]
pub(crate) struct ScopedWorkspaceGate {
    claims: Mutex<Vec<Claim>>,
    changed: Notify,
}

#[derive(Debug)]
pub(crate) struct WorkspaceLease {
    gate: Arc<ScopedWorkspaceGate>,
    identity: Arc<()>,
}

impl Drop for WorkspaceLease {
    fn drop(&mut self) {
        self.gate
            .claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|claim| !Arc::ptr_eq(&claim.identity, &self.identity));
        self.gate.changed.notify_waiters();
    }
}

impl WorkspaceLease {
    pub(crate) fn downgrade(self) -> Self {
        {
            let mut claims = self
                .gate
                .claims
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(claim) = claims
                .iter_mut()
                .find(|claim| Arc::ptr_eq(&claim.identity, &self.identity))
                && matches!(claim.access, Access::Write)
            {
                claim.access = Access::Read;
                if let Some(holder) = claim.holder.as_mut() {
                    holder.shared = true;
                }
            }
        }
        self.gate.changed.notify_waiters();
        self
    }

}

impl ScopedWorkspaceGate {
    pub(crate) fn holders(&self, limit: usize) -> (usize, Vec<WorkspaceGateHolder>) {
        let claims = self
            .claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let holders = claims.iter().filter_map(|claim| claim.holder.as_ref());
        (
            holders.clone().count(),
            holders.take(limit).cloned().collect(),
        )
    }

    async fn acquire(self: Arc<Self>, access: Access) -> WorkspaceLease {
        let lease = WorkspaceLease {
            gate: Arc::clone(&self),
            identity: Arc::new(()),
        };
        self.claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Claim {
                identity: Arc::clone(&lease.identity),
                access,
                admitted: false,
                holder: None,
            });
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            // Register before inspecting state so release cannot be lost
            // between that inspection and awaiting the notification.
            changed.as_mut().enable();
            {
                let mut claims = self
                    .claims
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // Only this lease's Drop removes its claim, and the lease is
                // still owned by this future until admission or cancellation.
                #[expect(
                    clippy::expect_used,
                    reason = "the live lease exclusively owns claim removal"
                )]
                let index = claims
                    .iter()
                    .position(|claim| Arc::ptr_eq(&claim.identity, &lease.identity))
                    .expect("live admission owns its claim");
                // A later disjoint request may pass, but never a conflicting
                // request ahead of an older waiter (including an opaque writer).
                let blocked = claims.iter().enumerate().any(|(other_index, other)| {
                    other_index != index
                        && (other.admitted || other_index < index)
                        && claims[index].access.conflicts(&other.access)
                });
                if !blocked {
                    claims[index].admitted = true;
                    claims[index].holder = WORKSPACE_GATE_CALL
                        .try_with(|call| {
                            call.admitted(matches!(claims[index].access, Access::Read))
                        })
                        .ok();
                    return lease;
                }
            }
            changed.await;
        }
    }

    fn try_acquire(self: Arc<Self>, access: Access) -> Result<WorkspaceLease, ()> {
        let mut claims = self
            .claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if claims.iter().any(|claim| access.conflicts(&claim.access)) {
            return Err(());
        }
        let identity = Arc::new(());
        let holder = WORKSPACE_GATE_CALL
            .try_with(|call| call.admitted(matches!(access, Access::Read)))
            .ok();
        claims.push(Claim {
            identity: Arc::clone(&identity),
            access,
            admitted: true,
            holder,
        });
        Ok(WorkspaceLease {
            gate: Arc::clone(&self),
            identity,
        })
    }

    pub(crate) async fn read_owned(self: Arc<Self>) -> WorkspaceLease {
        self.acquire(Access::Read).await
    }

    pub(crate) async fn write_owned(self: Arc<Self>) -> WorkspaceLease {
        self.acquire(Access::Write).await
    }

    pub(crate) fn try_read_owned(self: Arc<Self>) -> Result<WorkspaceLease, ()> {
        self.try_acquire(Access::Read)
    }

    pub(crate) fn try_write_owned(self: Arc<Self>) -> Result<WorkspaceLease, ()> {
        self.try_acquire(Access::Write)
    }

}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct NativeAdditions {
    root: PathBuf,
    cwd: PathBuf,
    paths: Vec<PathBuf>,
    directories: BTreeSet<PathBuf>,
}

#[cfg(unix)]
fn is_single_link_file(_path: &Path, metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;

    metadata.nlink() == 1
}

#[cfg(windows)]
fn is_single_link_file(path: &Path, _metadata: &std::fs::Metadata) -> bool {
    use std::mem::MaybeUninit;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION;
    use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandle;

    let Ok(file) = codex_file_system::open_regular_file_no_follow(path) else {
        return false;
    };
    let mut info = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: the file owns this live handle and the output is correctly sized.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return false;
    }
    // SAFETY: GetFileInformationByHandle filled the buffer on success.
    unsafe { info.assume_init() }.nNumberOfLinks == 1
}

#[cfg(not(any(unix, windows)))]
fn is_single_link_file(_path: &Path, _metadata: &std::fs::Metadata) -> bool {
    false
}

impl NativeAdditions {
    /// Absent targets claim their parent; existing ordinary files claim their
    /// canonical endpoint. Renames, symlinks, directory creation, remote paths
    /// and ambiguous Windows names retain the opaque workspace lease. The
    /// historical type name also covers guarded in-place text updates.
    pub(crate) async fn resolve(root: &Path, cwd: &Path, paths: &[PathBuf]) -> Option<Self> {
        if paths.is_empty() || paths.len() > 64 {
            return None;
        }
        let root = root.to_path_buf();
        let cwd = cwd.to_path_buf();
        let paths = paths.to_vec();
        // One filesystem worker per bounded footprint; cache parents shared
        // by multiple endpoints. The post-admission probe still reads freshly.
        tokio::task::spawn_blocking(move || Self::resolve_blocking(&root, &cwd, &paths))
            .await.ok().flatten()
    }

    fn resolve_blocking(root: &Path, cwd: &Path, paths: &[PathBuf]) -> Option<Self> {
        let root = std::fs::canonicalize(root).ok()?;
        let mut directories = BTreeSet::new();
        let mut canonical_parents: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
        for path in paths {
            if path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
            {
                return None;
            }
            let target = cwd.join(path);
            let name = target.file_name()?.to_str()?;
            if !name.is_ascii() || name.contains(':') {
                return None;
            }
            if cfg!(windows) {
                let stem = name.split('.').next()?.to_ascii_uppercase();
                if name.ends_with('.')
                    || name.ends_with(' ')
                    || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                    || ["COM", "LPT"].iter().any(|prefix| {
                        stem.strip_prefix(*prefix).is_some_and(|suffix| {
                            suffix.len() == 1 && matches!(suffix.as_bytes()[0], b'1'..=b'9')
                        })
                    })
                {
                    return None;
                }
            }
            let raw_parent = target.parent()?;
            let parent = match canonical_parents.entry(raw_parent.to_path_buf()) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.get().clone(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(std::fs::canonicalize(raw_parent).ok()?).clone()
                }
            };
            let relative = parent.strip_prefix(&root).ok()?;
            if relative.components().any(|part| {
                part.as_os_str()
                    .to_str()
                    .is_some_and(|part| part.eq_ignore_ascii_case(".git"))
            }) || name.eq_ignore_ascii_case(".git")
            {
                return None;
            }
            let parent_text = parent.to_str()?;
            if cfg!(windows) && !parent_text.is_ascii() {
                return None;
            }
            let endpoint = parent.join(name);
            let resource = match std::fs::symlink_metadata(&endpoint) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => parent,
                Ok(metadata) if metadata.is_file()
                    && !metadata.file_type().is_symlink()
                    && is_single_link_file(&endpoint, &metadata) =>
                {
                    std::fs::canonicalize(&endpoint).ok()?
                }
                _ => return None,
            };
            let resource_text = resource.to_str()?;
            if cfg!(windows) && !resource_text.is_ascii() {
                return None;
            }
            directories.insert(if cfg!(windows) {
                PathBuf::from(resource_text.to_ascii_lowercase())
            } else {
                resource
            });
        }
        Some(Self {
            root,
            cwd: cwd.to_path_buf(),
            paths: paths.to_vec(),
            directories,
        })
    }

    pub(crate) async fn acquire(self, gate: Arc<ScopedWorkspaceGate>) -> WorkspaceLease {
        let lease = Arc::clone(&gate)
            .acquire(Access::Additions(self.directories.clone()))
            .await;
        // A preceding opaque writer may have replaced a parent or created a
        // target while we waited. Do not retain a stale footprint in that case.
        if Self::resolve(&self.root, &self.cwd, &self.paths)
            .await
            .as_ref()
            == Some(&self)
        {
            lease
        } else {
            drop(lease);
            gate.write_owned().await
        }
    }
}
