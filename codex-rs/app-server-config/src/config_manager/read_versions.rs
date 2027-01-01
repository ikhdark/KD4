//! The user documents that clients last read, by version, so that a write based on an older one can be compared with today's.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;

use toml::Value as TomlValue;

const KEPT_VERSIONS: usize = 8;

#[derive(Clone, Default)]
pub(crate) struct ReadVersions(Arc<Mutex<VecDeque<(String, Arc<TomlValue>)>>>);

impl ReadVersions {
    pub(crate) fn remember(&self, version: &str, document: &TomlValue) {
        let mut kept = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        match kept.iter().position(|(known, _)| known == version) {
            Some(index) => {
                if let Some(entry) = kept.remove(index) {
                    kept.push_back(entry);
                }
            }
            None => {
                kept.push_back((version.to_string(), Arc::new(document.clone())));
                if kept.len() > KEPT_VERSIONS {
                    kept.pop_front();
                }
            }
        }
    }

    pub(crate) fn document(&self, version: &str) -> Option<Arc<TomlValue>> {
        let kept = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        kept.iter().find(|(known, _)| known == version).map(|(_, document)| Arc::clone(document))
    }
}
