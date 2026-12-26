//! Exact native recipe and required case identities, independent of edited source bytes.

use super::*;
use std::path::Path;
use std::sync::Arc;

pub(crate) type Identity = [u8; 32];

pub(crate) struct Recipe {
    pub(crate) feature: String,
    pub(crate) key: Identity,
    pub(crate) required: BTreeMap<String, Identity>,
    pub(crate) dependencies: Arc<BTreeSet<String>>,
}

pub(crate) fn path_key(path: &str) -> String {
    path.replace('/', "\\").to_ascii_lowercase()
}

pub(crate) fn contains_path(paths: &BTreeSet<String>, path: &Path) -> bool {
    path.to_str()
        .is_some_and(|path| paths.contains(&path_key(path)))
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
        let absent = binding
            .absent
            .iter()
            .map(|p| path_key(p))
            .collect::<BTreeSet<_>>();
        let baseline = binding.baseline.as_ref().and_then(|path| {
            self.pins
                .iter()
                .find(|pin| &pin.path == path)
                .map(|pin| (path_key(path), &pin.sha256))
        });
        let minimum = binding
            .coverage
            .keys()
            .map(|key| (key, binding.minimum.get(key).copied().unwrap_or(1)))
            .collect::<BTreeMap<_, _>>();
        let target = match self.build_identity() {
            Some(build) => json!({"build": build}),
            None => json!({"executable": path_key(&binding.target)}),
        };
        // Target and input digests can change while fixing a failure. The old
        // comparator and the recorded population, when used, must stay fixed.
        let scope = identity(json!({
            "feature": binding.feature,
            "target": target,
            "workdir": binding.workdir.as_deref().map(path_key),
            "baseline": baseline,
            "inputs": inputs,
            "absent": absent,
            "runs": self.runs,
            "coverage": binding.coverage,
            "minimum": minimum,
            "recorded_program": binding.recorded_program.as_deref().map(path_key),
            "recording": self.population.as_ref().map(|p| &p["pins"]),
        }));
        let mut cases = BTreeSet::new();
        let mut required = BTreeMap::new();
        for case in &binding.cases {
            let key = identity(json!([scope, case, case.origin]));
            cases.insert(key);
            // Follow-up and isolation probes are conditional. They are part of
            // their recipe's verdict, but are not mandatory independent rechecks.
            if case.follow_up.is_empty() && case.isolates.is_empty() {
                required.insert(case.id.clone(), key);
            }
        }
        Recipe {
            feature: binding.feature.clone(),
            key: identity(json!([scope, cases])),
            required,
            dependencies: Arc::new(inputs.into_iter().chain(absent).collect()),
        }
    }
}
