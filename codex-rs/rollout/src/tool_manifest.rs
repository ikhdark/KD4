//! The dictionary of persisted tool manifests that encodes and applies definitions.

mod delta;

use codex_protocol::protocol::ToolManifestDeltaEntry;
use codex_protocol::protocol::ToolManifestDeltaRemoval;
use codex_protocol::protocol::ToolManifestItem;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashMap;
use delta::apply_delta;
use delta::compute_delta;
use delta::delta_changes_each_collection;

#[derive(serde::Serialize)]
struct FullManifestRef<'a> {
    hash: &'a str,
    manifest: &'a Value,
}

fn serialized_bytes(value: &impl serde::Serialize) -> Option<usize> {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.checked_add(bytes.len())
                .ok_or_else(|| std::io::Error::other("manifest byte count overflow"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value).ok()?;
    Some(counter.0)
}

/// Retains definitions for the rollout writer lifetime. A later reference or
/// delta can still name an older hash. Only the working snapshot is expanded
/// on the ordinary writer path; inspection APIs materialize their results on
/// demand without changing that path.
#[derive(Clone, Debug, Default)]
pub struct ToolManifestDictionary {
    hashes: HashMap<String, usize>,
    history: Vec<StoredManifest>,
    current_hash: Option<String>,
    current: Option<(usize, Value)>,
    inspected: std::sync::OnceLock<HashMap<String, Value>>,
}

#[derive(Clone, Debug)]
struct StoredManifest {
    body: ManifestBody,
    depth: usize,
    inspected: std::sync::OnceLock<Value>,
}

#[derive(Clone, Debug)]
enum ManifestBody {
    Full(Value),
    Delta {
        // An immutable revision, not the latest definition for this hash:
        // replacing an equivalent definition must not change old snapshots.
        base: usize,
        added: Vec<ToolManifestDeltaEntry>,
        removed: Vec<ToolManifestDeltaRemoval>,
    },
}

impl PartialEq for ToolManifestDictionary {
    fn eq(&self, other: &Self) -> bool {
        self.current_hash == other.current_hash
            && self.hashes.len() == other.hashes.len()
            && self.hashes.iter().all(|(hash, index)| {
                other.hashes.get(hash).is_some_and(|other_index| {
                    self.resolved(*index) == other.resolved(*other_index)
                })
            })
    }
}

impl ToolManifestDictionary {
    pub fn manifests(&self) -> &HashMap<String, Value> {
        self.inspected.get_or_init(|| {
            self.hashes
                .iter()
                .map(|(hash, index)| (hash.clone(), self.resolved(*index).into_owned()))
                .collect()
        })
    }

    pub fn current_hash(&self) -> Option<&str> {
        self.current_hash.as_deref()
    }

    pub fn manifest(&self, hash: &str) -> Option<&Value> {
        let index = *self.hashes.get(hash)?;
        let entry = &self.history[index];
        Some(match &entry.body {
            ManifestBody::Full(value) => value,
            ManifestBody::Delta { .. } => entry.inspected.get_or_init(|| self.resolved(index).into_owned()),
        })
    }

    pub(crate) fn owned_manifest(&self, hash: &str) -> Option<Value> {
        self.hashes.get(hash).map(|index| self.resolved(*index).into_owned())
    }

    fn resolved(&self, mut index: usize) -> Cow<'_, Value> {
        let mut edits = Vec::new();
        let mut value = loop {
            if let Some((current, value)) = &self.current
                && *current == index
            {
                break Cow::Borrowed(value);
            }
            let entry = &self.history[index];
            if let Some(value) = entry.inspected.get() {
                break Cow::Borrowed(value);
            }
            match &entry.body {
                ManifestBody::Full(value) => break Cow::Borrowed(value),
                ManifestBody::Delta { base, added, removed } => {
                    edits.push((added, removed));
                    index = *base;
                }
            }
        };
        for (added, removed) in edits.into_iter().rev() {
            // apply() validates each delta against this immutable base before
            // admitting it to history. Indices always point backwards.
            #[expect(clippy::expect_used)]
            let expanded = apply_delta(value.as_ref(), added, removed)
                .expect("previously validated manifest delta");
            value = Cow::Owned(expanded);
        }
        value
    }

    fn select(&mut self, hash: String, index: usize) {
        if self.current.as_ref().is_none_or(|(current, _)| *current != index) {
            self.current = matches!(&self.history[index].body, ManifestBody::Delta { .. })
                .then(|| (index, self.resolved(index).into_owned()));
        }
        self.current_hash = Some(hash);
    }

    fn install(&mut self, hash: String, manifest: Value, delta: Option<ManifestBody>) {
        let index = self.history.len();
        // Periodic full checkpoints keep arbitrary historical lookups bounded
        // without requiring an expanded snapshot for every historical hash.
        const MAX_DELTA_DEPTH: usize = 32;
        let (body, depth) = match delta {
            Some(delta @ ManifestBody::Delta { base, .. })
                if self.history[base].depth < MAX_DELTA_DEPTH =>
            {
                self.current = Some((index, manifest));
                (delta, self.history[base].depth + 1)
            }
            _ => {
                self.current = None;
                (ManifestBody::Full(manifest), 0)
            }
        };
        self.history.push(StoredManifest {
            body,
            depth,
            inspected: std::sync::OnceLock::new(),
        });
        self.hashes.insert(hash.clone(), index);
        self.current_hash = Some(hash);
        self.inspected.take();
    }

    /// Applies a persisted definition, delta, or reference.
    pub fn apply(&mut self, item: &ToolManifestItem) -> Result<(), String> {
        let (value, delta) = if let Some(value) = &item.manifest {
            (Cow::Borrowed(value), None)
        } else if let Some(base_hash) = &item.base_hash {
            let index = *self.hashes.get(base_hash)
                .ok_or_else(|| base_manifest_unavailable(base_hash))?;
            let base = self.resolved(index);
            let value = apply_delta(base.as_ref(), &item.added, &item.removed)?;
            (Cow::Owned(value), Some(ManifestBody::Delta {
                base: index,
                added: item.added.clone(),
                removed: item.removed.clone(),
            }))
        } else {
            let index = *self.hashes.get(&item.hash)
                .ok_or_else(|| referenced_manifest_unavailable(&item.hash))?;
            self.select(item.hash.clone(), index);
            return Ok(());
        };

        if let Some(&index) = self.hashes.get(&item.hash) {
            let existing = self.resolved(index);
            if same_manifest_representation(existing.as_ref(), value.as_ref()) {
                self.select(item.hash.clone(), index);
                return Ok(());
            }
            if existing.as_ref() != value.as_ref() {
                return Err(conflicting_definition(&item.hash));
            }
        }
        self.install(item.hash.clone(), value.into_owned(), delta);
        Ok(())
    }

    /// Encodes a full runtime snapshot as one definition per hash and compact
    /// references thereafter. New definitions use a delta when the current
    /// manifest has the supported collection shape.
    pub fn encode(&mut self, hash: String, manifest: Value) -> Result<ToolManifestItem, String> {
        self.encode_definition(hash, Cow::Owned(manifest), None)
    }

    fn encode_definition(
        &mut self,
        hash: String,
        manifest: Cow<'_, Value>,
        incoming_delta: Option<&ToolManifestItem>,
    ) -> Result<ToolManifestItem, String> {
        if let Some(&index) = self.hashes.get(&hash) {
            if self.resolved(index).as_ref() != manifest.as_ref() {
                return Err(conflicting_definition(&hash));
            }
            self.select(hash.clone(), index);
            return Ok(ToolManifestItem::reference(hash));
        }

        let encoded = self.current_hash.as_ref().and_then(|base_hash| {
            let index = *self.hashes.get(base_hash)?;
            let base = self.resolved(index);
            let mut full_bytes = None;
            let mut is_smaller = |delta: &ToolManifestItem| {
                serialized_bytes(delta)
                    .zip(*full_bytes.get_or_insert_with(|| {
                        serialized_bytes(&FullManifestRef {
                            hash: &hash,
                            manifest: manifest.as_ref(),
                        })
                    }))
                    .is_some_and(|(delta, full)| delta < full)
            };

            if let Some(item) = incoming_delta
                .filter(|item| item.base_hash.as_ref() == Some(base_hash))
                .filter(|item| delta_changes_each_collection(item, base.as_ref(), manifest.as_ref()))
                .filter(|item| is_smaller(item))
            {
                return Some((index, item.clone()));
            }

            let (added, removed) = compute_delta(base.as_ref(), manifest.as_ref())?;
            let delta = ToolManifestItem::delta(hash.clone(), base_hash.clone(), added, removed);
            is_smaller(&delta).then_some((index, delta))
        });

        let (encoded, stored) = if let Some((base, mut delta)) = encoded {
            delta.added.sort_by(|left, right| {
                left.collection
                    .cmp(&right.collection)
                    .then(left.index.cmp(&right.index))
            });
            delta.removed.sort_by(|left, right| {
                left.collection
                    .cmp(&right.collection)
                    .then(left.name.cmp(&right.name))
            });
            // Decode the actual emitted delta. When a legacy full snapshot
            // has a distinct key order, preserve the exact in-memory view.
            let base_value = self.resolved(base);
            let stored = apply_delta(base_value.as_ref(), &delta.added, &delta.removed)
                .ok()
                .filter(|decoded| same_manifest_representation(decoded, manifest.as_ref()))
                .map(|_| ManifestBody::Delta {
                    base,
                    added: delta.added.clone(),
                    removed: delta.removed.clone(),
                });
            (delta, stored)
        } else {
            (ToolManifestItem::full(hash.clone(), manifest.as_ref().clone()), None)
        };
        self.install(hash, manifest.into_owned(), stored);
        Ok(encoded)
    }

    pub fn encode_item(&mut self, item: &ToolManifestItem) -> Result<ToolManifestItem, String> {
        if item.is_reference() {
            let index = *self.hashes.get(&item.hash)
                .ok_or_else(|| referenced_manifest_unavailable(&item.hash))?;
            self.select(item.hash.clone(), index);
            return Ok(item.clone());
        }

        if let Some(manifest) = item.manifest.as_ref() {
            return self.encode_definition(item.hash.clone(), Cow::Borrowed(manifest), None);
        }

        let base_hash = item.base_hash.as_ref()
            .ok_or_else(|| "tool manifest delta has no base hash".to_string())?;
        let index = *self.hashes.get(base_hash)
            .ok_or_else(|| base_manifest_unavailable(base_hash))?;
        let base = self.resolved(index);
        let manifest = apply_delta(base.as_ref(), &item.added, &item.removed)?;
        self.encode_definition(item.hash.clone(), Cow::Owned(manifest), Some(item))
    }
}

fn conflicting_definition(hash: &str) -> String {
    format!("tool manifest hash {hash} resolves to conflicting definitions")
}

fn same_manifest_representation(left: &Value, right: &Value) -> bool {
    // JSON object equality ignores key order, but persisted legacy definitions
    // and later full snapshots can expose that order. Retain the previous
    // replacement behavior when a definition differs only in key order.
    match (left, right) {
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right.iter())
                    .all(|((left_key, left), (right_key, right))| {
                        left_key == right_key && same_manifest_representation(left, right)
                    })
        }
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| same_manifest_representation(left, right))
        }
        _ => left == right,
    }
}

fn base_manifest_unavailable(hash: &str) -> String {
    format!("tool manifest base hash {hash} is unavailable")
}

fn referenced_manifest_unavailable(hash: &str) -> String {
    format!("tool manifest reference hash {hash} is unavailable")
}
