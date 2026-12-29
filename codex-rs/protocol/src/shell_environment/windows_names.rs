//! Compares environment variable names the way Windows does.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

/// Apply an explicit overlay after an earlier environment layer.
/// Windows names use ordinal case-insensitive identity. Within a layer, the
/// lexicographically last spelling wins; across layers, the overlay wins.
pub fn apply_env_overlay(env: &mut HashMap<String, String>, overlay: HashMap<String, String>) {
    *env = WindowsEnvironment::from_layer(std::mem::take(env))
        .with_overlay(overlay)
        .into_map();
}

/// Runtime defaults and reserved names are case-insensitive. Match native
/// Windows identity even when a caller supplies a non-ASCII spelling.
pub fn env_name_eq_ignore_case(left: &str, right: &str) -> bool {
    if !left.is_ascii() || !right.is_ascii() {
        return WindowsEnvironmentKey::new(left.as_ref()) == WindowsEnvironmentKey::new(right.as_ref());
    }
    left.eq_ignore_ascii_case(right)
}

/// The identity of a Windows environment name, with its UTF-16 representation
/// prepared once for ordered lookups.
pub struct WindowsEnvironmentKey(Vec<u16>);

impl WindowsEnvironmentKey {
    pub fn new(name: &OsStr) -> Self {
        Self(name.encode_wide().collect())
    }

    pub fn utf16_len(&self) -> usize {
        self.0.len()
    }
}

impl Ord for WindowsEnvironmentKey {
    fn cmp(&self, other: &Self) -> Ordering {
        let (left, right) = (&self.0, &other.0);
        if left.is_empty() || right.is_empty() {
            return left.cmp(right);
        }
        let (Ok(left_len), Ok(right_len)) = (i32::try_from(left.len()), i32::try_from(right.len()))
        else {
            // Names this long cannot enter a Windows environment block.
            return left.cmp(right);
        };
        // SAFETY: Both UTF-16 buffers remain live and are passed with their exact lengths.
        let order = unsafe {
            windows_sys::Win32::Globalization::CompareStringOrdinal(
                left.as_ptr(),
                left_len,
                right.as_ptr(),
                right_len,
                1,
            )
        };
        match order {
            1 => Ordering::Less,
            2 => Ordering::Equal,
            3 => Ordering::Greater,
            _ => left.cmp(right),
        }
    }
}

impl PartialOrd for WindowsEnvironmentKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for WindowsEnvironmentKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for WindowsEnvironmentKey {}

#[derive(Default)]
pub(super) struct WindowsEnvironment(BTreeMap<WindowsEnvironmentKey, (String, String)>);

impl WindowsEnvironment {
    pub(super) fn from_layer(layer: impl IntoIterator<Item = (String, String)>) -> Self {
        Self::from_filtered_layer(layer, |_| true)
    }

    pub(super) fn from_filtered_layer(
        layer: impl IntoIterator<Item = (String, String)>,
        mut keep: impl FnMut(&WindowsEnvironmentKey) -> bool,
    ) -> Self {
        let mut indexed: BTreeMap<WindowsEnvironmentKey, (String, String)> = BTreeMap::new();
        for (key, value) in layer {
            let identity = WindowsEnvironmentKey::new(key.as_ref());
            if !keep(&identity) {
                continue;
            }
            match indexed.entry(identity) {
                std::collections::btree_map::Entry::Occupied(mut entry) => {
                    if key >= entry.get().0 {
                        entry.insert((key, value));
                    }
                }
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert((key, value));
                }
            }
        }
        Self(indexed)
    }

    pub(super) fn with_overlay(mut self, overlay: impl IntoIterator<Item = (String, String)>) -> Self {
        self.0.extend(Self::from_layer(overlay).0);
        self
    }

    pub(super) fn insert(&mut self, key: String, value: String) {
        self.0
            .insert(WindowsEnvironmentKey::new(key.as_ref()), (key, value));
    }

    pub(super) fn contains_key(&self, key: &str) -> bool {
        self.0
            .contains_key(&WindowsEnvironmentKey::new(key.as_ref()))
    }

    pub(super) fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) {
        self.0.retain(|_, (key, _)| keep(key));
    }

    pub(super) fn into_map(self) -> HashMap<String, String> {
        self.0.into_values().collect()
    }
}
