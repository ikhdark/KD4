//! A one-shot, read-only retrieval workspace. This is not a general Windows
//! process sandbox: the launcher must still reject every restricted process.
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemPath;
use codex_protocol::permissions::FileSystemSandboxKind;
use codex_utils_absolute_path::AbsolutePathBuf;
use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;

const PREFIX: &str = "kd4-retrieval-";
static FIXTURE: OnceLock<RetrievalFixture> = OnceLock::new();

pub struct RetrievalFixture {
    root: AbsolutePathBuf,
    files: BTreeMap<String, String>,
    // Deny replacement/writes until this dedicated CLI process exits. Search
    // uses the original paths, so locking only leaf files would not suffice.
    leases: Vec<File>,
}

pub fn retrieval_fixture() -> Option<&'static RetrievalFixture> {
    FIXTURE.get()
}

fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "invalid retrieval fixture or launch scope",
    )
}

impl RetrievalFixture {
    pub fn root(&self) -> &Path {
        self.root.as_path()
    }

    pub fn files(&self) -> &BTreeMap<String, String> {
        &self.files
    }

    // Never use a model-supplied path for a filesystem operation. A file or
    // directory must be addressable by its exact manifest spelling.
    pub fn scope(&self, input: &str) -> Option<String> {
        if input.is_empty() || input.len() > 1024 {
            return None;
        }
        let path = Path::new(input);
        let rel = if path.is_absolute() {
            path.strip_prefix(self.root()).ok()?
        } else {
            path
        };
        let mut parts = Vec::new();
        for component in rel.components() {
            match component {
                std::path::Component::CurDir => {}
                std::path::Component::Normal(part) => parts.push(part.to_str()?),
                _ => return None,
            }
        }
        let name = parts.join("/");
        if name.is_empty() || self.files.contains_key(&name) {
            return Some(name);
        }
        let prefix = format!("{name}/");
        self.files
            .keys()
            .any(|key| key.starts_with(&prefix))
            .then_some(name)
    }

    pub fn honors(&self, profile: &PermissionProfile) -> bool {
        let policy = profile
            .file_system_sandbox_policy()
            .materialize_project_roots_with_workspace_roots(std::slice::from_ref(&self.root));
        policy.kind == FileSystemSandboxKind::Restricted
            && !profile.network_sandbox_policy().is_enabled()
            && !policy.entries.is_empty()
            && policy.entries.iter().all(|e| {
                e.access == FileSystemAccessMode::Read
                    && matches!(&e.path, FileSystemPath::Path { path } if path == &self.root)
            })
    }

    #[cfg(windows)]
    fn load(&mut self, relative: &str, remaining: &mut u64) -> io::Result<()> {
        use std::os::windows::fs::MetadataExt;
        use std::os::windows::fs::OpenOptionsExt;
        if self.leases.len() >= 256 || relative.len() > 512 || relative.matches('/').count() > 16 {
            return Err(denied());
        }
        let path = self.root().join(relative);
        // FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT; FILE_SHARE_READ.
        let file = File::options()
            .read(true)
            .share_mode(1)
            .custom_flags(0x0220_0000)
            .open(&path)?;
        let metadata = file.metadata()?;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(denied());
        }
        if metadata.is_dir() {
            self.leases.push(file);
            let before = self.files.len();
            for entry in std::fs::read_dir(&path)? {
                let name = entry?.file_name().into_string().map_err(|_| denied())?;
                if relative.is_empty() && name == ".git" {
                    continue;
                }
                if name.starts_with('.')
                    || name.ends_with('.')
                    || !name
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
                {
                    return Err(denied());
                }
                let next = if relative.is_empty() {
                    name
                } else {
                    format!("{relative}/{name}")
                };
                self.load(&next, remaining)?;
            }
            if before == self.files.len() {
                return Err(denied());
            }
        } else {
            if !metadata.is_file()
                || metadata.len() > (*remaining).min(1024 * 1024)
                || !matches!(path.extension().and_then(|p| p.to_str()), Some("rs" | "py"))
            {
                return Err(denied());
            }
            let mut text = String::new();
            (&file).take(metadata.len() + 1).read_to_string(&mut text)?;
            if text.len() as u64 != metadata.len() || text.contains('\0') {
                return Err(denied());
            }
            *remaining -= metadata.len();
            self.files.insert(relative.to_owned(), text);
            self.leases.push(file);
        }
        Ok(())
    }
}

pub fn is_retrieval_profile(id: &str) -> bool {
    id.strip_prefix(PREFIX)
        .is_some_and(|digest| digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Recognize the single-process work/home layout without opening a corpus or
/// granting any authority. Retrieval still requires its own profile and digest.
pub fn is_isolated_exec_layout(cwd: &Path, home: &Path) -> io::Result<bool> {
    let Some(arm) = cwd.parent() else {
        return Ok(false);
    };
    Ok(std::env::args_os().nth(1).as_deref() == Some("exec".as_ref())
        && cwd.file_name() == Some("work".as_ref())
        && cwd == std::env::current_dir()?
        && home == arm.join("home")
        && std::env::var_os("CODEX_HOME").as_deref().map(Path::new) == Some(home)
        && std::env::var_os("CODEX_SQLITE_HOME").map(std::path::PathBuf::from)
            == Some(home.join("sqlite")))
}

/// Called only for the initial explicit profile selection. Never enter this
/// backend by probing available profiles, changing turns, or loading a worker.
pub fn bind_retrieval_fixture(
    id: &str,
    profile: &PermissionProfile,
    cwd: &Path,
    home: &Path,
) -> io::Result<()> {
    let expected = id.strip_prefix(PREFIX).ok_or_else(denied)?;
    if !is_isolated_exec_layout(cwd, home)? {
        return Err(denied());
    }
    if let Some(existing) = retrieval_fixture() {
        return if existing.root() == cwd
            && existing.honors(profile)
            && existing.digest() == expected
        {
            Ok(())
        } else {
            Err(denied())
        };
    }
    let mut fixture = RetrievalFixture {
        root: AbsolutePathBuf::from_absolute_path(cwd)?,
        files: BTreeMap::new(),
        leases: Vec::new(),
    };
    if !fixture.honors(profile) {
        return Err(denied());
    }
    #[cfg(windows)]
    fixture.load("", &mut (8 * 1024 * 1024))?;
    if fixture.files.is_empty() || fixture.digest() != expected {
        return Err(denied());
    }
    FIXTURE.set(fixture).map_err(|_| denied())
}

impl RetrievalFixture {
    fn digest(&self) -> String {
        let mut hash = Sha256::new();
        for (path, body) in &self.files {
            hash.update(path.as_bytes());
            hash.update([0]);
            hash.update(Sha256::digest(body.as_bytes()));
        }
        hash.finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}
