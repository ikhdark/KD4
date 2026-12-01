use codex_protocol::protocol::ToolManifestDeltaEntry;
use codex_protocol::protocol::ToolManifestDeltaRemoval;
use codex_protocol::protocol::ToolManifestItem;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::HashSet;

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

/// Retains definitions for the rollout writer lifetime. An arbitrary later
/// reference or persisted delta may still name an older hash after a resume.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolManifestDictionary {
    manifests: HashMap<String, Value>,
    current_hash: Option<String>,
}

impl ToolManifestDictionary {
    pub fn manifests(&self) -> &HashMap<String, Value> {
        &self.manifests
    }

    pub fn current_hash(&self) -> Option<&str> {
        self.current_hash.as_deref()
    }

    pub fn manifest(&self, hash: &str) -> Option<&Value> {
        self.manifests.get(hash)
    }

    /// Applies a persisted definition, delta, or reference and retains the full
    /// reconstructed manifest under its hash.
    pub fn apply(&mut self, item: &ToolManifestItem) -> Result<(), String> {
        let manifest = if let Some(manifest) = &item.manifest {
            Cow::Borrowed(manifest)
        } else if let Some(base_hash) = &item.base_hash {
            let base = self
                .manifests
                .get(base_hash)
                .ok_or_else(|| format!("tool manifest base hash {base_hash} is unavailable"))?;
            Cow::Owned(apply_delta(base, &item.added, &item.removed)?)
        } else {
            if !self.manifests.contains_key(&item.hash) {
                return Err(format!(
                    "tool manifest reference hash {} is unavailable",
                    item.hash
                ));
            }
            self.current_hash = Some(item.hash.clone());
            return Ok(());
        };

        match self.manifests.get(&item.hash) {
            Some(existing) if same_manifest_representation(existing, manifest.as_ref()) => {}
            Some(existing) if existing != manifest.as_ref() => {
                return Err(conflicting_definition(&item.hash));
            }
            _ => {
                self.manifests.insert(item.hash.clone(), manifest.into_owned());
            }
        }
        self.current_hash = Some(item.hash.clone());
        Ok(())
    }

    fn is_known_definition(&self, hash: &str, manifest: &Value) -> Result<bool, String> {
        match self.manifests.get(hash) {
            Some(existing) if existing != manifest => Err(conflicting_definition(hash)),
            Some(_) => Ok(true),
            None => Ok(false),
        }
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
        if self.is_known_definition(&hash, manifest.as_ref())? {
            self.current_hash = Some(hash.clone());
            return Ok(ToolManifestItem::reference(hash));
        }

        let encoded = self.current_hash.as_ref().and_then(|base_hash| {
            let base = self.manifests.get(base_hash)?;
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
                .filter(|item| delta_changes_each_collection(item, base, manifest.as_ref()))
                .filter(|item| is_smaller(item))
            {
                return Some(item.clone());
            }

            let (added, removed) = compute_delta(base, manifest.as_ref())?;
            let delta = ToolManifestItem::delta(hash.clone(), base_hash.clone(), added, removed);
            is_smaller(&delta).then_some(delta)
        });

        let encoded = if let Some(mut delta) = encoded {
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
            delta
        } else {
            ToolManifestItem::full(hash.clone(), manifest.as_ref().clone())
        };
        self.manifests.insert(hash.clone(), manifest.into_owned());
        self.current_hash = Some(hash);
        Ok(encoded)
    }

    pub fn encode_item(&mut self, item: &ToolManifestItem) -> Result<ToolManifestItem, String> {
        if item.is_reference() {
            if !self.manifests.contains_key(&item.hash) {
                return Err(format!(
                    "tool manifest reference hash {} is unavailable",
                    item.hash
                ));
            }
            self.current_hash = Some(item.hash.clone());
            return Ok(item.clone());
        }

        if let Some(manifest) = item.manifest.as_ref() {
            return self.encode_definition(item.hash.clone(), Cow::Borrowed(manifest), None);
        }

        let base_hash = item
            .base_hash
            .as_ref()
            .ok_or_else(|| "tool manifest delta has no base hash".to_string())?;
        let base = self
            .manifests
            .get(base_hash)
            .ok_or_else(|| format!("tool manifest base hash {base_hash} is unavailable"))?;
        let manifest = apply_delta(base, &item.added, &item.removed)?;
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

fn delta_changes_each_collection(item: &ToolManifestItem, base: &Value, manifest: &Value) -> bool {
    // A re-encoded delta has never named unchanged collections. Offline
    // consumers also use the touched collection names to classify changes.
    item.added
        .iter()
        .map(|entry| entry.collection.as_str())
        .chain(item.removed.iter().map(|entry| entry.collection.as_str()))
        .collect::<HashSet<_>>()
        .into_iter()
        .all(|collection| base.get(collection) != manifest.get(collection))
}

#[derive(Clone, PartialEq)]
struct NamedEntry<'a> {
    name: String,
    value: &'a Value,
}

fn named_entries(values: &[Value]) -> Vec<NamedEntry<'_>> {
    let mut occurrences = HashMap::<String, usize>::new();
    values
        .iter()
        .map(|value| {
            let base_name = value
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    value
                        .get("type")
                        .and_then(Value::as_str)
                        .map(|kind| format!("@type:{kind}"))
                })
                .unwrap_or_else(|| "@anonymous".to_string());
            let occurrence = occurrences.entry(base_name.clone()).or_default();
            let name = if *occurrence == 0 {
                base_name
            } else {
                format!("{base_name}#{occurrence}")
            };
            *occurrence += 1;
            NamedEntry {
                name,
                value,
            }
        })
        .collect()
}

fn compute_delta(
    base: &Value,
    target: &Value,
) -> Option<(Vec<ToolManifestDeltaEntry>, Vec<ToolManifestDeltaRemoval>)> {
    let base = base.as_object()?;
    let target = target.as_object()?;
    let keys = base
        .keys()
        .chain(target.keys())
        .map(String::as_str)
        .collect::<HashSet<_>>();
    let mut added = Vec::new();
    let mut removed = Vec::new();

    let mut remaining_cells = 1_000_000usize;
    for key in keys {
        let base_value = base.get(key)?;
        let target_value = target.get(key)?;
        if base_value == target_value {
            continue;
        }
        match (base_value.as_array(), target_value.as_array()) {
            (Some(base_values), Some(target_values)) => {
                let base_entries = named_entries(base_values);
                let target_entries = named_entries(target_values);
                for entries in [&base_entries, &target_entries] {
                    let mut names = HashSet::with_capacity(entries.len());
                    if entries.iter().any(|entry| !names.insert(&entry.name)) {
                        return None;
                    }
                }

                // Match on names assigned in the full collections (including
                // occurrence suffixes), then budget only the unmatched middle.
                let prefix = base_entries
                    .iter()
                    .zip(&target_entries)
                    .take_while(|(base, target)| base == target)
                    .count();
                let suffix = base_entries[prefix..]
                    .iter()
                    .rev()
                    .zip(target_entries[prefix..].iter().rev())
                    .take_while(|(base, target)| base == target)
                    .count();
                let base_end = base_entries.len() - suffix;
                let target_end = target_entries.len() - suffix;
                let base_middle = &base_entries[prefix..base_end];
                let matches = longest_common_subsequence(
                    base_middle,
                    &target_entries[prefix..target_end],
                    &mut remaining_cells,
                )?;
                let matched_base = matches
                    .iter()
                    .map(|(base_index, _)| *base_index)
                    .collect::<HashSet<_>>();
                let matched_target = matches
                    .iter()
                    .map(|(_, target_index)| *target_index)
                    .collect::<HashSet<_>>();

                removed.extend(
                    base_middle
                        .iter()
                        .enumerate()
                        .filter(|(index, _)| !matched_base.contains(index))
                        .map(|(_, entry)| ToolManifestDeltaRemoval {
                            collection: key.to_string(),
                            name: entry.name.clone(),
                        }),
                );
                added.extend(
                    target_entries
                        .into_iter()
                        .skip(prefix)
                        .take(target_end - prefix)
                        .enumerate()
                        .filter(|(index, _)| !matched_target.contains(index))
                        .map(|(index, entry)| ToolManifestDeltaEntry {
                            collection: key.to_string(),
                            name: entry.name,
                            index: prefix + index,
                            value: entry.value.clone(),
                        }),
                );
            }
            _ => return None,
        }
    }

    Some((added, removed))
}

fn same_order_matches(
    base: &[NamedEntry<'_>],
    target: &[NamedEntry<'_>],
) -> Option<Vec<(usize, usize)>> {
    // The caller has checked that each name identifies at most one entry in
    // each collection. Unchanged entries with that name are the only possible
    // matches; if their target positions increase, every one can be kept.
    let target_positions = target
        .iter()
        .enumerate()
        .map(|(index, entry)| (entry.name.as_str(), index))
        .collect::<HashMap<_, _>>();
    let mut matches = Vec::new();
    for (base_index, entry) in base.iter().enumerate() {
        let Some(&target_index) = target_positions.get(entry.name.as_str()) else {
            continue;
        };
        if entry != &target[target_index] {
            continue;
        }
        if matches
            .last()
            .is_some_and(|&(_, previous)| previous >= target_index)
        {
            return None;
        }
        matches.push((base_index, target_index));
    }
    Some(matches)
}

fn longest_common_subsequence(
    base: &[NamedEntry<'_>],
    target: &[NamedEntry<'_>],
    remaining_cells: &mut usize,
) -> Option<Vec<(usize, usize)>> {
    match (base, target) {
        ([], _) | (_, []) => return Some(Vec::new()),
        ([entry], _) => {
            let matched = target.iter().position(|other| other == entry);
            return Some(matched.into_iter().map(|index| (0, index)).collect());
        }
        (_, [entry]) => {
            let matched = base.iter().position(|other| other == entry);
            return Some(matched.into_iter().map(|index| (index, 0)).collect());
        }
        _ => {}
    }

    if let Some(matches) = same_order_matches(base, target) {
        return Some(matches);
    }

    let cells = base
        .len()
        .checked_add(1)?
        .checked_mul(target.len().checked_add(1)?)?;
    *remaining_cells = remaining_cells.checked_sub(cells)?;
    let mut lengths = vec![vec![0usize; target.len() + 1]; base.len() + 1];
    for base_index in (0..base.len()).rev() {
        for target_index in (0..target.len()).rev() {
            lengths[base_index][target_index] = if base[base_index] == target[target_index] {
                lengths[base_index + 1][target_index + 1] + 1
            } else {
                lengths[base_index + 1][target_index].max(lengths[base_index][target_index + 1])
            };
        }
    }

    let mut matches = Vec::new();
    let (mut base_index, mut target_index) = (0, 0);
    while base_index < base.len() && target_index < target.len() {
        if base[base_index] == target[target_index] {
            matches.push((base_index, target_index));
            base_index += 1;
            target_index += 1;
        } else if lengths[base_index + 1][target_index] >= lengths[base_index][target_index + 1] {
            base_index += 1;
        } else {
            target_index += 1;
        }
    }
    Some(matches)
}

fn apply_delta(
    base: &Value,
    added: &[ToolManifestDeltaEntry],
    removed: &[ToolManifestDeltaRemoval],
) -> Result<Value, String> {
    let mut manifest = base
        .as_object()
        .cloned()
        .ok_or_else(|| "tool manifest delta base must be an object".to_string())?;
    let mut collections = std::collections::BTreeMap::<&str, (Vec<_>, Vec<_>)>::new();
    for entry in added {
        collections
            .entry(entry.collection.as_str())
            .or_default()
            .0
            .push(entry);
    }
    for entry in removed {
        collections
            .entry(entry.collection.as_str())
            .or_default()
            .1
            .push(entry);
    }

    for (collection, (mut additions, removals)) in collections {
        let values = manifest
            .get_mut(collection)
            .and_then(Value::as_array_mut)
            .ok_or_else(|| format!("tool manifest collection {collection} is unavailable"))?;
        let names = named_entries(values)
            .into_iter()
            .map(|entry| entry.name)
            .collect::<Vec<_>>();
        let unique_names = names.iter().map(String::as_str).collect::<HashSet<_>>();
        if unique_names.len() != names.len() {
            return Err(format!(
                "ambiguous tool manifest identities in {collection}"
            ));
        }
        let mut removal_ids = HashSet::new();
        for entry in removals {
            if !removal_ids.insert(entry.name.as_str())
                || !unique_names.contains(entry.name.as_str())
            {
                return Err(format!(
                    "invalid tool manifest removal {collection}/{}",
                    entry.name
                ));
            }
        }
        let survivor_count = values.len() - removal_ids.len();
        let mut survivors = std::mem::take(values)
            .into_iter()
            .zip(names)
            .filter_map(|(value, name)| (!removal_ids.contains(name.as_str())).then_some(value));

        let mut merged = Vec::with_capacity(survivor_count + additions.len());
        additions.sort_by_key(|entry| entry.index);
        let mut previous_index = None;
        let mut identities = HashSet::new();
        for (placed, entry) in additions.iter().enumerate() {
            if previous_index == Some(entry.index) || !identities.insert(&entry.name) {
                return Err(format!("duplicate tool manifest addition in {collection}"));
            }
            // Preserve the sequential-insertion bounds and diagnostic. Sorted
            // unique indices are final positions, so each survivor is moved once.
            let current_len = survivor_count + placed;
            if entry.index > current_len {
                return Err(format!(
                    "tool manifest delta index {} exceeds collection {collection} length {}",
                    entry.index, current_len,
                ));
            }
            let preceding_survivors = entry.index - merged.len();
            merged.extend(survivors.by_ref().take(preceding_survivors));
            merged.push(entry.value.clone());
            previous_index = Some(entry.index);
        }
        merged.extend(survivors);
        let reconstructed = named_entries(&merged);
        let mut final_names = HashSet::new();
        if reconstructed
            .iter()
            .any(|entry| !final_names.insert(&entry.name))
            || additions
                .iter()
                .any(|entry| reconstructed[entry.index].name != entry.name)
        {
            return Err(format!(
                "invalid tool manifest addition identity in {collection}"
            ));
        }
        *values = merged;
    }
    Ok(Value::Object(manifest))
}

