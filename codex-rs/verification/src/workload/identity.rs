//! Exact native recipe, case and file identities, independent of edited source bytes.

use super::*;
use codex_utils_absolute_path::normalize_for_native_workdir;
use std::path::Path;
use std::path::PathBuf;

pub(crate) type Identity = [u8; 32];

/// The one spelling in which two names of a file are compared. A canonical root
/// carries the verbatim prefix, but Cargo, rustc and declared inputs do not.
/// Always open and report the file by the name it was given. Case stays
/// significant: a Windows directory can distinguish names by case.
pub(crate) fn endpoint(path: impl AsRef<Path>) -> PathBuf {
    normalize_for_native_workdir(path)
}

pub(crate) struct Recipe {
    pub(crate) feature: String,
    pub(crate) key: Identity,
    pub(crate) cases: BTreeMap<String, Identity>,
}

/// A looser key, for deciding that two names may be the same file.
pub(crate) fn path_key(path: &str) -> String {
    endpoint(path)
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase()
}

pub(super) fn identity(value: Value) -> Identity {
    sha2::Sha256::digest(value.to_string()).into()
}

impl Session {
    pub(crate) fn recipe(&self) -> Recipe {
        let binding = &self.binding;
        let inputs = binding
            .inputs
            .iter()
            .map(|p| path_key(p))
            .collect::<BTreeSet<_>>();
        let target = match self.build_identity() {
            Some(build) => json!({"build": build}),
            None => json!({"executable": path_key(&binding.target)}),
        };
        // Target and input digests can change while fixing a failure.
        let scope = identity(json!({
            "feature": binding.feature,
            "obligation_id": binding.obligation_id,
            "target": target,
            "workdir": binding.workdir.as_deref().map(path_key),
            "inputs": inputs,
            "runs": self.runs,
            "coverage": binding.coverage,
        }));
        let cases = binding
            .cases
            .iter()
            .map(|case| (case.id.clone(), identity(json!([scope, case]))))
            .collect::<BTreeMap<_, _>>();
        Recipe {
            feature: binding.feature.clone(),
            key: identity(json!([scope, cases])),
            cases,
        }
    }
}
