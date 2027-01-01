//! Owns joining the places that miss the same declaration, because one edit settles them all.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::unresolved::Unresolved;

const MAX_PLACES: usize = 3;

/// One thing that is missing.
#[derive(Clone, Debug, Serialize)]
pub struct Cause {
    pub missing: String,
    /// The file that would have to declare it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declares: Option<String>,
    /// The first places that name it, as `file:line`.
    pub at: Vec<String>,
    pub places: usize,
    /// Every file that names it.
    #[serde(skip)]
    pub files: Vec<String>,
}

/// The causes behind these names, with the most widely used first.
pub fn causes(unresolved: Vec<Unresolved>) -> Vec<Cause> {
    let mut found = BTreeMap::<(String, Option<String>), Cause>::new();
    for name in unresolved {
        let key = (name.detail.clone(), name.declares.clone());
        let cause = found.entry(key).or_insert_with(|| Cause {
            missing: name.detail, declares: name.declares, at: Vec::new(), places: 0, files: Vec::new(),
        });
        cause.places += 1;
        if cause.at.len() < MAX_PLACES {
            cause.at.push(format!("{}:{}", name.file, name.line));
        }
        if !cause.files.contains(&name.file) {
            cause.files.push(name.file);
        }
    }
    let mut causes = found.into_values().collect::<Vec<_>>();
    causes.sort_by_key(|cause| std::cmp::Reverse(cause.places));
    causes
}
